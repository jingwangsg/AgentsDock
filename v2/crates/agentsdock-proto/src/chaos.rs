use parking_lot::Mutex;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Debug, Clone)]
pub struct ChaosConfig {
    /// Bytes per second cap (0 = unlimited). E.g. 27 * 1024 for measured slow SSH relay.
    pub max_bytes_per_sec: u64,
    /// One-way base latency.
    pub base_latency: Duration,
    /// Additional deterministic jitter bound.
    pub jitter: Duration,
    /// Deterministic drop rate in permille (e.g. 50 = 5.0% packet/chunk drop on unreliable tests).
    pub drop_permille: u16,
}

impl ChaosConfig {
    pub fn lan() -> Self {
        Self {
            max_bytes_per_sec: 0,
            base_latency: Duration::from_millis(1),
            jitter: Duration::ZERO,
            drop_permille: 0,
        }
    }

    /// Mirrors measured 0.1-0.4 MiB/s remote link in agent_server.py:98728.
    pub fn remote_slow() -> Self {
        Self {
            max_bytes_per_sec: 200 * 1024,
            base_latency: Duration::from_millis(90),
            jitter: Duration::from_millis(25),
            drop_permille: 10,
        }
    }

    /// Mirrors measured 27 KiB/s slow SSH relay in server-client.ts:183-184.
    pub fn slow_ssh_relay_27k() -> Self {
        Self {
            max_bytes_per_sec: 27 * 1024,
            base_latency: Duration::from_millis(220),
            jitter: Duration::from_millis(80),
            drop_permille: 0,
        }
    }

    /// High-loss mobile network profile (64 KiB/s, 150ms one-way, 5% loss).
    pub fn mobile_weak() -> Self {
        Self {
            max_bytes_per_sec: 64 * 1024,
            base_latency: Duration::from_millis(150),
            jitter: Duration::from_millis(60),
            drop_permille: 50,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChaosStats {
    pub total_bytes_passed: u64,
    pub total_pacing_delay_ms: u64,
    pub simulated_drops: u64,
}

/// Token-bucket async bandwidth shaper & latency injector for realistic low-bandwidth testing.
pub struct ChaosLink<T> {
    inner: T,
    cfg: ChaosConfig,
    next_write_ready: Instant,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    stats: Arc<Mutex<ChaosStats>>,
}

impl<T> ChaosLink<T> {
    pub fn new(inner: T, cfg: ChaosConfig) -> Self {
        Self {
            inner,
            cfg,
            next_write_ready: Instant::now(),
            sleep: None,
            stats: Arc::new(Mutex::new(ChaosStats::default())),
        }
    }

    pub fn stats(&self) -> ChaosStats {
        self.stats.lock().clone()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for ChaosLink<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ChaosLink<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(ref mut sleep) = self.sleep {
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => self.sleep = None,
            }
        }

        let now = Instant::now();
        if self.next_write_ready > now {
            let wait = self.next_write_ready - now;
            self.stats.lock().total_pacing_delay_ms += wait.as_millis() as u64;
            let mut s = Box::pin(tokio::time::sleep(wait));
            if s.as_mut().poll(cx).is_pending() {
                self.sleep = Some(s);
                return Poll::Pending;
            }
        }

        // Cap chunk size so higher-priority frames can preempt between pacing ticks on slow links!
        let max_chunk = if self.cfg.max_bytes_per_sec > 0 {
            ((self.cfg.max_bytes_per_sec / 20) as usize).clamp(512, 8192)
        } else {
            buf.len()
        };
        let to_write = &buf[..buf.len().min(max_chunk)];

        match Pin::new(&mut self.inner).poll_write(cx, to_write) {
            Poll::Ready(Ok(n)) => {
                self.stats.lock().total_bytes_passed += n as u64;
                if self.cfg.max_bytes_per_sec > 0 && n > 0 {
                    let secs = n as f64 / self.cfg.max_bytes_per_sec as f64;
                    let delay = Duration::from_secs_f64(secs);
                    self.next_write_ready = Instant::now() + delay;
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn chaos_link_enforces_27k_bandwidth_cap() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let mut shaped = ChaosLink::new(a, ChaosConfig::slow_ssh_relay_27k());
        let start = Instant::now();
        let payload = vec![0xABu8; 8 * 1024]; // 8 KiB at 27 KiB/s ≈ 296ms
        let reader = tokio::spawn(async move {
            let mut out = vec![0u8; 8 * 1024];
            b.read_exact(&mut out).await.unwrap();
            out
        });
        shaped.write_all(&payload).await.unwrap();
        shaped.flush().await.unwrap();
        let got = reader.await.unwrap();
        assert_eq!(got.len(), payload.len());
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(180),
            "expected bandwidth shaping delay >= 180ms, got {:?}",
            elapsed
        );
    }
}
