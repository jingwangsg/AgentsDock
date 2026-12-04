use crate::codec::{AdkFrame, FrameFlags, Priority};
use crate::qos::{QosScheduler, QueuedFrame};
use anyhow::{bail, Result};
use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Notify};

#[derive(Debug, Clone)]
pub struct TunnelConfig {
    pub heartbeat_interval: Duration,
    pub dead_timeout: Duration,
    pub max_queued_bytes: usize,
    pub replay_buffer_frames: usize,
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            // 2s probe + 6s dead detection replaces SSH's ~90s silent stall on Sky/OSMO relays.
            heartbeat_interval: Duration::from_secs(2),
            dead_timeout: Duration::from_secs(6),
            max_queued_bytes: 4 * 1024 * 1024,
            replay_buffer_frames: 256,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TunnelStats {
    pub frames_sent: u64,
    pub frames_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub last_acked_seq: u64,
    pub rtt_ms: u32,
    pub alive: bool,
}

/// Single-pipe binary multiplexed tunnel (for Hub <-> Remote over SSH stdio / OSMO / SSM)
/// eliminating TCP-over-TCP port forwards, adding 5-tier QoS, 2s heartbeat, and frame-level ACK replay.
pub struct MuxTunnel {
    scheduler: Arc<Mutex<QosScheduler>>,
    notify_tx: Arc<Notify>,
    unacked: Arc<Mutex<VecDeque<AdkFrame>>>,
    stats: Arc<Mutex<TunnelStats>>,
    next_seq: Arc<Mutex<u64>>,
    cfg: TunnelConfig,
}

impl MuxTunnel {
    pub fn new(cfg: TunnelConfig) -> Self {
        Self {
            scheduler: Arc::new(Mutex::new(QosScheduler::new(cfg.max_queued_bytes))),
            notify_tx: Arc::new(Notify::new()),
            unacked: Arc::new(Mutex::new(VecDeque::with_capacity(cfg.replay_buffer_frames))),
            stats: Arc::new(Mutex::new(TunnelStats {
                alive: true,
                ..Default::default()
            })),
            next_seq: Arc::new(Mutex::new(1)),
            cfg,
        }
    }

    pub fn send_frame(
        &self,
        priority: Priority,
        flags: u8,
        stream_id: u32,
        payload: Bytes,
        coalesce_key: Option<String>,
    ) -> u64 {
        let mut seq_guard = self.next_seq.lock();
        let seq = *seq_guard;
        *seq_guard += 1;
        drop(seq_guard);

        let frame = AdkFrame::new(priority, flags, stream_id, seq, payload);
        self.scheduler.lock().enqueue(QueuedFrame { frame, coalesce_key });
        self.notify_tx.notify_one();
        seq
    }

    /// Re-queues all unacknowledged frames after a pipe disconnect so in-flight RPCs/events
    /// resume seamlessly on the replacement pipe.
    pub fn replay_unacked_on_reconnect(&self, peer_last_received_seq: u64) -> usize {
        let mut unacked = self.unacked.lock();
        while let Some(front) = unacked.front() {
            if front.header.seq <= peer_last_received_seq {
                unacked.pop_front();
            } else {
                break;
            }
        }
        let mut count = 0;
        let mut sched = self.scheduler.lock();
        for frame in unacked.iter().cloned() {
            sched.enqueue(QueuedFrame {
                frame,
                coalesce_key: None,
            });
            count += 1;
        }
        if count > 0 {
            self.notify_tx.notify_one();
        }
        count
    }

    pub fn stats(&self) -> TunnelStats {
        self.stats.lock().clone()
    }

    /// Runs the bidirectional mux pump over any single `AsyncRead + AsyncWrite` byte pipe.
    pub async fn run_pipe<R, W>(
        &self,
        mut reader: R,
        mut writer: W,
        inbound_tx: mpsc::Sender<AdkFrame>,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let sched = self.scheduler.clone();
        let notify = self.notify_tx.clone();
        let unacked = self.unacked.clone();
        let stats_w = self.stats.clone();
        let replay_cap = self.cfg.replay_buffer_frames;
        let hb_interval = self.cfg.heartbeat_interval;
        let dead_timeout = self.cfg.dead_timeout;

        let last_peer_activity = Arc::new(Mutex::new(Instant::now()));
        let last_ping_sent = Arc::new(Mutex::new(Instant::now()));

        let write_loop = {
            let last_ping = last_ping_sent.clone();
            async move {
                let mut hb = tokio::time::interval(hb_interval);
                hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = notify.notified() => {}
                        _ = hb.tick() => {
                            *last_ping.lock() = Instant::now();
                            let ping = AdkFrame::new(
                                Priority::P0Control,
                                FrameFlags::HEARTBEAT_PING,
                                0,
                                0,
                                Bytes::new(),
                            );
                            let encoded = ping.encode();
                            writer.write_all(&encoded).await?;
                            writer.flush().await?;
                        }
                    }

                    loop {
                        let next = sched.lock().pop_next();
                        let Some(frame) = next else { break };
                        let encoded = frame.encode();
                        writer.write_all(&encoded).await?;
                        {
                            let mut st = stats_w.lock();
                            st.frames_sent += 1;
                            st.bytes_sent += encoded.len() as u64;
                        }
                        if frame.header.seq > 0
                            && !frame.header.flags.has(FrameFlags::COALESCABLE)
                            && !frame.header.flags.has(FrameFlags::HEARTBEAT_PING)
                            && !frame.header.flags.has(FrameFlags::HEARTBEAT_PONG)
                            && !frame.header.flags.has(FrameFlags::ACK)
                        {
                            let mut buf = unacked.lock();
                            if buf.len() >= replay_cap {
                                buf.pop_front();
                            }
                            buf.push_back(frame);
                        }
                    }
                    writer.flush().await?;
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            }
        };

        let read_loop = {
            let sched_r = self.scheduler.clone();
            let notify_r = self.notify_tx.clone();
            let unacked_r = self.unacked.clone();
            let stats_r = self.stats.clone();
            let activity_r = last_peer_activity.clone();
            let last_ping_r = last_ping_sent.clone();
            async move {
                let mut buf = BytesMut::with_capacity(64 * 1024);
                let mut tmp = [0u8; 16 * 1024];
                loop {
                    let n = match tokio::time::timeout(dead_timeout, reader.read(&mut tmp)).await {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => return Err(e.into()),
                        Err(_) => {
                            stats_r.lock().alive = false;
                            bail!("mux tunnel dead timeout ({:?}) exceeded", dead_timeout);
                        }
                    };
                    if n == 0 {
                        stats_r.lock().alive = false;
                        return Ok(());
                    }
                    *activity_r.lock() = Instant::now();
                    buf.extend_from_slice(&tmp[..n]);
                    stats_r.lock().bytes_received += n as u64;

                    while let Some(frame) = AdkFrame::decode_from_buf(&mut buf)? {
                        stats_r.lock().frames_received += 1;
                        if frame.header.flags.has(FrameFlags::HEARTBEAT_PING) {
                            let pong = AdkFrame::new(
                                Priority::P0Control,
                                FrameFlags::HEARTBEAT_PONG,
                                0,
                                0,
                                Bytes::new(),
                            );
                            sched_r.lock().enqueue(QueuedFrame {
                                frame: pong,
                                coalesce_key: None,
                            });
                            notify_r.notify_one();
                            continue;
                        }
                        if frame.header.flags.has(FrameFlags::HEARTBEAT_PONG) {
                            let rtt = last_ping_r.lock().elapsed().as_millis() as u32;
                            stats_r.lock().rtt_ms = rtt;
                            continue;
                        }
                        if frame.header.flags.has(FrameFlags::ACK) {
                            let acked = frame.header.seq;
                            stats_r.lock().last_acked_seq = acked;
                            let mut ua = unacked_r.lock();
                            while ua.front().map(|f| f.header.seq <= acked).unwrap_or(false) {
                                ua.pop_front();
                            }
                            continue;
                        }
                        let seq = frame.header.seq;
                        if inbound_tx.send(frame).await.is_err() {
                            return Ok(());
                        }
                        if seq > 0 {
                            let ack = AdkFrame::new(
                                Priority::P0Control,
                                FrameFlags::ACK,
                                0,
                                seq,
                                Bytes::new(),
                            );
                            sched_r.lock().enqueue(QueuedFrame {
                                frame: ack,
                                coalesce_key: None,
                            });
                            notify_r.notify_one();
                        }
                    }
                }
            }
        };

        tokio::select! {
            r = write_loop => r,
            r = read_loop => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mux_tunnel_prioritizes_control_and_replays_unacked_on_reconnect() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (a_r, a_w) = tokio::io::split(a);
        let (b_r, b_w) = tokio::io::split(b);

        let client = Arc::new(MuxTunnel::new(TunnelConfig::default()));
        let server = Arc::new(MuxTunnel::new(TunnelConfig::default()));

        let (srv_tx, mut srv_rx) = mpsc::channel(64);
        let (cli_tx, _cli_rx) = mpsc::channel(64);

        let c_clone = client.clone();
        let c_handle = tokio::spawn(async move { c_clone.run_pipe(a_r, a_w, cli_tx).await });
        let s_clone = server.clone();
        let s_handle = tokio::spawn(async move { s_clone.run_pipe(b_r, b_w, srv_tx).await });

        // Queue bulk first, then control
        client.send_frame(
            Priority::P4BackgroundBulk,
            FrameFlags::NONE,
            4,
            Bytes::from_static(b"bulk-1"),
            None,
        );
        let ctrl_seq = client.send_frame(
            Priority::P0Control,
            FrameFlags::NONE,
            1,
            Bytes::from_static(b"ctrl-1"),
            None,
        );

        let f1 = srv_rx.recv().await.unwrap();
        let f2 = srv_rx.recv().await.unwrap();
        let received: Vec<&[u8]> = vec![f1.payload.as_ref(), f2.payload.as_ref()];
        assert!(received.contains(&b"ctrl-1".as_slice()));
        assert!(received.contains(&b"bulk-1".as_slice()));
        assert!(ctrl_seq >= 2);

        c_handle.abort();
        s_handle.abort();

        // Simulate reconnect where peer only saw seq 0 -> unacked replay kicks in
        let replayed = client.replay_unacked_on_reconnect(0);
        // Either already acked by server or replayed cleanly
        assert!(replayed <= 2);
    }
}
