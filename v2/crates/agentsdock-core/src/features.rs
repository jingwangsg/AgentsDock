use agentsdock_proto::{
    Event, QueuedTurn, Session, WorkspaceGitFile, WorkspaceGitSnapshot,
};
use anyhow::{anyhow, bail, Result};
use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, Timelike, Utc,
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

/// Guarantees that late async responses from an abandoned server profile or chat selection
/// can NEVER mutate the newly active server/chat state (exact parity with RendererProfileScope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileScopeFence {
    pub profile_id: String,
    pub profile_generation: u64,
    pub switch_epoch: u64,
}

impl ProfileScopeFence {
    pub fn matches(&self, current: &ProfileScopeFence) -> bool {
        self.profile_id == current.profile_id
            && self.profile_generation == current.profile_generation
            && self.switch_epoch == current.switch_epoch
    }
}

/// Exact parity with Electron/Mobile sessionSort:
/// unarchived before archived -> pinned before unpinned -> shared folder_order -> folder alpha -> sort_order -> created_at.
pub fn sort_sessions(sessions: &mut [Session], shared_folder_order: &[String]) {
    let folder_rank: HashMap<String, usize> = shared_folder_order
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.to_lowercase(), idx))
        .collect();

    sessions.sort_by(|a, b| {
        a.archived
            .cmp(&b.archived)
            .then_with(|| {
                if !a.archived && !b.archived {
                    (!a.pinned).cmp(&(!b.pinned))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| {
                let fa = if a.archived || a.pinned {
                    String::new()
                } else {
                    a.folder
                        .as_deref()
                        .unwrap_or("General")
                        .to_lowercase()
                };
                let fb = if b.archived || b.pinned {
                    String::new()
                } else {
                    b.folder
                        .as_deref()
                        .unwrap_or("General")
                        .to_lowercase()
                };
                let ra = folder_rank.get(&fa).copied().unwrap_or(usize::MAX);
                let rb = folder_rank.get(&fb).copied().unwrap_or(usize::MAX);
                ra.cmp(&rb).then_with(|| fa.cmp(&fb))
            })
            .then_with(|| a.sort_order.cmp(&b.sort_order))
            .then_with(|| {
                a.created_at
                    .as_deref()
                    .unwrap_or(&a.id)
                    .cmp(b.created_at.as_deref().unwrap_or(&b.id))
            })
    });
}

/// Reorders queued turns deterministically by moving `queued_id` to `new_index`.
pub fn reorder_queued_turns(turns: &mut Vec<QueuedTurn>, queued_id: &str, new_index: usize) -> bool {
    let Some(pos) = turns.iter().position(|t| t.id == queued_id) else {
        return false;
    };
    let item = turns.remove(pos);
    let target = new_index.min(turns.len());
    turns.insert(target, item);
    for (idx, t) in turns.iter_mut().enumerate() {
        t.position = idx as i64;
    }
    true
}

/// Parses 5-field (standard POSIX/UNIX cron: `min hour dom month dow`) or
/// 6-field (`sec min hour dom month dow`, matching Python `croniter(..., second_at_beginning=True)`)
/// cron expressions and computes the next upcoming UTC firing timestamp.
pub fn parse_and_next_cron(expr: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
    parse_and_next_cron_in_tz(expr, after, None, None)
}

/// Parses 5-field (`min hour dom month dow`) or 6-field (`sec min hour dom month dow`)
/// POSIX/UNIX cron expressions and computes the next strictly upcoming firing timestamp
/// (returned in UTC) evaluated in `timezone` (UTC, fixed offset `+HH:MM`/`-HH:MM`, or
/// system IANA timezone like `America/New_York`), with optional deterministic `hash_seed`
/// for Jenkins/croniter `H` / `H(a-b)` hashed fields.
pub fn parse_and_next_cron_in_tz(
    expr: &str,
    after: DateTime<Utc>,
    timezone: Option<&str>,
    hash_seed: Option<&str>,
) -> Result<DateTime<Utc>> {
    let schedule = PosixCronSchedule::parse(expr, hash_seed)?;
    let tz = CronTimeZone::resolve(timezone)?;
    schedule.next_after(after, &tz, expr)
}

#[derive(Debug, Clone)]
struct PosixCronSchedule {
    secs: u64,
    mins: u64,
    hours: u32,
    doms: u32,
    months: u16,
    dows: u8, // bit 0 = Sun, 1 = Mon, ..., 6 = Sat
    dom_restricted: bool,
    dow_restricted: bool,
}

impl PosixCronSchedule {
    fn parse(expr: &str, hash_seed: Option<&str>) -> Result<Self> {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            bail!("invalid cron expression '{}': empty expression", expr);
        }
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let (sec_str, min_str, hour_str, dom_str, month_str, dow_str) = match fields.len() {
            5 => ("0", fields[0], fields[1], fields[2], fields[3], fields[4]),
            6 => (
                fields[0], fields[1], fields[2], fields[3], fields[4], fields[5],
            ),
            _ => bail!(
                "invalid cron expression '{}': expected 5 or 6 fields, got {}",
                expr,
                fields.len()
            ),
        };

        let seed = hash_seed.unwrap_or("");
        let secs = parse_cron_field(sec_str, CronFieldKind::Second, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))?;
        let mins = parse_cron_field(min_str, CronFieldKind::Minute, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))?;
        let hours = parse_cron_field(hour_str, CronFieldKind::Hour, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))? as u32;
        let doms = parse_cron_field(dom_str, CronFieldKind::DayOfMonth, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))? as u32;
        let months = parse_cron_field(month_str, CronFieldKind::Month, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))? as u16;
        let dows = parse_cron_field(dow_str, CronFieldKind::DayOfWeek, seed)
            .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))? as u8;

        let dom_restricted = !matches!(dom_str, "*" | "?");
        let dow_restricted = !matches!(dow_str, "*" | "?");

        Ok(Self {
            secs,
            mins,
            hours,
            doms,
            months,
            dows,
            dom_restricted,
            dow_restricted,
        })
    }

    fn matches_day(&self, year: i32, month: u32, day: u32) -> bool {
        let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
            return false;
        };
        let dom_ok = (self.doms & (1u32 << day)) != 0;
        let dow = date.weekday().num_days_from_sunday(); // 0=Sun..=6=Sat
        let dow_ok = (self.dows & (1u8 << dow)) != 0;
        match (self.dom_restricted, self.dow_restricted) {
            (false, false) => true,
            (true, false) => dom_ok,
            (false, true) => dow_ok,
            // POSIX / Vixie cron: when both dom and dow are restricted, either match fires.
            (true, true) => dom_ok || dow_ok,
        }
    }

    fn next_after(
        &self,
        after: DateTime<Utc>,
        tz: &CronTimeZone,
        raw_expr: &str,
    ) -> Result<DateTime<Utc>> {
        // Cron occurrences have nanosecond == 0; the earliest whole second strictly > `after`
        // is always `after.timestamp() + 1` (since `timestamp()` floors toward -inf).
        let min_utc_sec = after
            .timestamp()
            .checked_add(1)
            .ok_or_else(|| anyhow!("timestamp overflow for cron '{}'", raw_expr))?;
        let start_local = tz.utc_to_local(min_utc_sec)?;
        let start_year = start_local.year();
        let max_year = start_year + 28; // Full Gregorian leap cycle (handles Feb 29 across century gaps).

        let mut year = start_year;
        let mut month = start_local.month();
        let mut day = start_local.day();
        let mut hour = start_local.hour();
        let mut minute = start_local.minute();
        let mut second = start_local.second();

        while year <= max_year {
            // 1. Month
            let Some(m) = next_set_bit(self.months as u64, month, 12) else {
                year += 1;
                month = 1;
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if m != month {
                month = m;
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
            }

            // 2. Day of month / day of week
            let dim = days_in_month(year, month);
            let mut found_day = None;
            if day <= dim {
                for d in day..=dim {
                    if self.matches_day(year, month, d) {
                        found_day = Some(d);
                        break;
                    }
                }
            }
            let Some(d) = found_day else {
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if d != day {
                day = d;
                hour = 0;
                minute = 0;
                second = 0;
            }

            // 3. Hour
            let Some(h) = next_set_bit(self.hours as u64, hour, 23) else {
                day += 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };
            if h != hour {
                hour = h;
                minute = 0;
                second = 0;
            }

            // 4. Minute
            let Some(mi) = next_set_bit(self.mins, minute, 59) else {
                hour += 1;
                minute = 0;
                second = 0;
                if hour >= 24 {
                    hour = 0;
                    day += 1;
                }
                continue;
            };
            if mi != minute {
                minute = mi;
                second = 0;
            }

            // 5. Second
            let Some(s) = next_set_bit(self.secs, second, 59) else {
                minute += 1;
                second = 0;
                if minute >= 60 {
                    minute = 0;
                    hour += 1;
                    if hour >= 24 {
                        hour = 0;
                        day += 1;
                    }
                }
                continue;
            };
            second = s;

            let Some(naive) = NaiveDate::from_ymd_opt(year, month, day)
                .and_then(|dt| dt.and_hms_opt(hour, minute, second))
            else {
                day += 1;
                hour = 0;
                minute = 0;
                second = 0;
                continue;
            };

            // Convert local wall time to its first valid UTC instant (fold == 0).
            // Nonexistent DST spring-gap wall times return None and are skipped cleanly;
            // fall-back fold == 1 repeats have first occurrence < min_utc_sec and are skipped.
            if let Some(utc_dt) = tz.local_to_utc_first(naive) {
                if utc_dt.timestamp() >= min_utc_sec {
                    return Ok(utc_dt);
                }
            }

            let next = naive + Duration::seconds(1);
            year = next.year();
            month = next.month();
            day = next.day();
            hour = next.hour();
            minute = next.minute();
            second = next.second();
        }

        bail!("cron expression '{}' has no future occurrence", raw_expr)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CronFieldKind {
    Second,
    Minute,
    Hour,
    DayOfMonth,
    Month,
    DayOfWeek,
}

impl CronFieldKind {
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Second => (0, 59),
            Self::Minute => (0, 59),
            Self::Hour => (0, 23),
            Self::DayOfMonth => (1, 31),
            Self::Month => (1, 12),
            Self::DayOfWeek => (0, 7),
        }
    }

    /// Upper bound for wildcard/hash spans (dow wraps 7->0; dom bare H caps at 28 so every month fires).
    fn canonical_max(self, for_bare_hash: bool) -> u32 {
        match self {
            Self::DayOfWeek => 6,
            Self::DayOfMonth if for_bare_hash => 28,
            _ => self.bounds().1,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Second => "sec",
            Self::Minute => "min",
            Self::Hour => "hour",
            Self::DayOfMonth => "dom",
            Self::Month => "month",
            Self::DayOfWeek => "dow",
        }
    }
}

fn parse_cron_value(token: &str, kind: CronFieldKind) -> Result<u32> {
    let upper = token.trim().to_ascii_uppercase();
    if upper.is_empty() {
        bail!("empty value in {} field", kind.tag());
    }
    let val = match kind {
        CronFieldKind::Month => match upper.as_str() {
            "JAN" => 1,
            "FEB" => 2,
            "MAR" => 3,
            "APR" => 4,
            "MAY" => 5,
            "JUN" => 6,
            "JUL" => 7,
            "AUG" => 8,
            "SEP" => 9,
            "OCT" => 10,
            "NOV" => 11,
            "DEC" => 12,
            _ => upper
                .parse::<u32>()
                .map_err(|_| anyhow!("invalid {} token '{}'", kind.tag(), token))?,
        },
        CronFieldKind::DayOfWeek => match upper.as_str() {
            "SUN" => 0,
            "MON" => 1,
            "TUE" => 2,
            "WED" => 3,
            "THU" => 4,
            "FRI" => 5,
            "SAT" => 6,
            _ => upper
                .parse::<u32>()
                .map_err(|_| anyhow!("invalid {} token '{}'", kind.tag(), token))?,
        },
        _ => upper
            .parse::<u32>()
            .map_err(|_| anyhow!("invalid {} token '{}'", kind.tag(), token))?,
    };
    let (lo, hi) = kind.bounds();
    if val < lo || val > hi {
        bail!(
            "{} value {} out of range {}..={}",
            kind.tag(),
            val,
            lo,
            hi
        );
    }
    Ok(val)
}

fn cron_field_hash(seed: &str, kind: CronFieldKind, item_idx: usize) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(b"\0");
    hasher.update(kind.tag().as_bytes());
    hasher.update(b"\0");
    hasher.update((item_idx as u64).to_be_bytes());
    let digest = hasher.finalize();
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

fn set_cron_bit(mask: &mut u64, val: u32, kind: CronFieldKind) {
    let bit = if kind == CronFieldKind::DayOfWeek {
        val % 7
    } else {
        val
    };
    *mask |= 1u64 << bit;
}

fn parse_cron_field(field: &str, kind: CronFieldKind, hash_seed: &str) -> Result<u64> {
    if field.is_empty() {
        bail!("empty {} field", kind.tag());
    }
    let mut mask = 0u64;
    let (min_val, _) = kind.bounds();
    let max_val = kind.canonical_max(false);

    for (item_idx, raw_item) in field.split(',').enumerate() {
        let item = raw_item.trim();
        if item.is_empty() {
            bail!("empty list item in {} field '{}'", kind.tag(), field);
        }
        let mut slash_parts = item.split('/');
        let base = slash_parts.next().unwrap();
        let step = match (slash_parts.next(), slash_parts.next()) {
            (None, None) => None,
            (Some(s), None) => {
                let n = s
                    .parse::<u32>()
                    .map_err(|_| anyhow!("invalid step '{}' in {} field", s, kind.tag()))?;
                if n == 0 {
                    bail!("step must be >= 1 in {} field", kind.tag());
                }
                Some(n)
            }
            _ => bail!("invalid step syntax '{}' in {} field", item, kind.tag()),
        };

        let base_upper = base.to_ascii_uppercase();
        if base == "*"
            || (base == "?" && matches!(kind, CronFieldKind::DayOfMonth | CronFieldKind::DayOfWeek))
        {
            let s = step.unwrap_or(1);
            let mut v = min_val;
            while v <= max_val {
                set_cron_bit(&mut mask, v, kind);
                v += s;
            }
        } else if base_upper == "H" {
            let lo = min_val;
            let hi = kind.canonical_max(true);
            let h = cron_field_hash(hash_seed, kind, item_idx);
            if let Some(s) = step {
                let span = (hi - lo + 1) as u64;
                let offset = (h % (s as u64).min(span)) as u32;
                let mut v = lo + offset;
                while v <= hi {
                    set_cron_bit(&mut mask, v, kind);
                    v += s;
                }
            } else {
                let picked = lo + (h % (hi - lo + 1) as u64) as u32;
                set_cron_bit(&mut mask, picked, kind);
            }
        } else if let Some(inner) = base_upper
            .strip_prefix("H(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let mut range_parts = inner.split('-');
            let (Some(a_str), Some(b_str), None) = (
                range_parts.next(),
                range_parts.next(),
                range_parts.next(),
            ) else {
                bail!("invalid hashed range '{}' in {} field", base, kind.tag());
            };
            let lo = parse_cron_value(a_str, kind)?;
            let mut hi = parse_cron_value(b_str, kind)?;
            if kind == CronFieldKind::DayOfWeek && lo > 0 && hi == 0 {
                hi = 7;
            }
            if lo > hi {
                bail!("invalid range '{}' in {} field: start > end", base, kind.tag());
            }
            let h = cron_field_hash(hash_seed, kind, item_idx);
            if let Some(s) = step {
                let span = (hi - lo + 1) as u64;
                let offset = (h % (s as u64).min(span)) as u32;
                let mut v = lo + offset;
                while v <= hi {
                    set_cron_bit(&mut mask, v, kind);
                    v += s;
                }
            } else {
                let picked = lo + (h % (hi - lo + 1) as u64) as u32;
                set_cron_bit(&mut mask, picked, kind);
            }
        } else if base.contains('-') {
            let mut range_parts = base.split('-');
            let (Some(a_str), Some(b_str), None) = (
                range_parts.next(),
                range_parts.next(),
                range_parts.next(),
            ) else {
                bail!("invalid range '{}' in {} field", base, kind.tag());
            };
            let lo = parse_cron_value(a_str, kind)?;
            let mut hi = parse_cron_value(b_str, kind)?;
            if kind == CronFieldKind::DayOfWeek && lo > 0 && hi == 0 {
                hi = 7;
            }
            if lo > hi {
                bail!("invalid range '{}' in {} field: start > end", base, kind.tag());
            }
            let s = step.unwrap_or(1);
            let mut v = lo;
            while v <= hi {
                set_cron_bit(&mut mask, v, kind);
                v += s;
            }
        } else {
            let val = parse_cron_value(base, kind)?;
            if let Some(s) = step {
                let start = if kind == CronFieldKind::DayOfWeek && val == 7 {
                    0
                } else {
                    val
                };
                let mut v = start;
                while v <= max_val {
                    set_cron_bit(&mut mask, v, kind);
                    v += s;
                }
            } else {
                set_cron_bit(&mut mask, val, kind);
            }
        }
    }

    if mask == 0 {
        bail!("empty value set in {} field '{}'", kind.tag(), field);
    }
    Ok(mask)
}

fn next_set_bit(mask: u64, from: u32, max: u32) -> Option<u32> {
    if from > max {
        return None;
    }
    let shifted = mask >> from;
    if shifted == 0 {
        return None;
    }
    let val = from + shifted.trailing_zeros();
    if val <= max {
        Some(val)
    } else {
        None
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[derive(Debug, Clone)]
pub struct CronTimeZone(CronTimeZoneInner);

#[derive(Debug, Clone)]
enum CronTimeZoneInner {
    Fixed(FixedOffset),
    Tzif(TzifZone),
}

impl CronTimeZone {
    pub fn resolve(timezone: Option<&str>) -> Result<Self> {
        let raw = timezone.unwrap_or("").trim();
        if raw.is_empty()
            || raw.eq_ignore_ascii_case("UTC")
            || raw.eq_ignore_ascii_case("Etc/UTC")
            || raw.eq_ignore_ascii_case("GMT")
            || raw.eq_ignore_ascii_case("Etc/GMT")
            || raw.eq_ignore_ascii_case("Z")
        {
            return Ok(Self(CronTimeZoneInner::Fixed(
                FixedOffset::east_opt(0).unwrap(),
            )));
        }
        if let Some(fixed) = parse_fixed_offset(raw) {
            return Ok(Self(CronTimeZoneInner::Fixed(fixed)));
        }
        let tzif = TzifZone::load_system_iana(raw)?;
        Ok(Self(CronTimeZoneInner::Tzif(tzif)))
    }

    pub fn offset_at_utc(&self, unix_sec: i64) -> i32 {
        match &self.0 {
            CronTimeZoneInner::Fixed(off) => off.local_minus_utc(),
            CronTimeZoneInner::Tzif(zone) => zone.offset_at_utc(unix_sec),
        }
    }

    pub fn utc_to_local(&self, unix_sec: i64) -> Result<NaiveDateTime> {
        let off = self.offset_at_utc(unix_sec) as i64;
        let local_sec = unix_sec
            .checked_add(off)
            .ok_or_else(|| anyhow!("local timestamp overflow"))?;
        DateTime::from_timestamp(local_sec, 0)
            .map(|dt| dt.naive_utc())
            .ok_or_else(|| anyhow!("invalid local timestamp"))
    }

    /// Converts a local wall clock `naive` to its earliest valid UTC instant (`fold == 0`).
    /// Returns `None` if `naive` falls in a nonexistent DST spring-forward gap.
    pub fn local_to_utc_first(&self, naive: NaiveDateTime) -> Option<DateTime<Utc>> {
        let local_sec = naive.and_utc().timestamp();
        match &self.0 {
            CronTimeZoneInner::Fixed(off) => {
                let utc_sec = local_sec.checked_sub(off.local_minus_utc() as i64)?;
                DateTime::from_timestamp(utc_sec, 0)
            }
            CronTimeZoneInner::Tzif(zone) => {
                let mut candidates = Vec::with_capacity(6);
                for probe in [local_sec - 86_400, local_sec, local_sec + 86_400] {
                    let off = zone.offset_at_utc(probe);
                    if !candidates.contains(&off) {
                        candidates.push(off);
                    }
                }
                for tr in &zone.transitions {
                    if (tr.time - local_sec).abs() <= 86_400 {
                        let before = zone.offset_at_utc(tr.time - 1);
                        if !candidates.contains(&before) {
                            candidates.push(before);
                        }
                        if !candidates.contains(&tr.utoff) {
                            candidates.push(tr.utoff);
                        }
                    }
                }
                if let Some(ref rule) = zone.footer {
                    if !candidates.contains(&rule.std_utoff) {
                        candidates.push(rule.std_utoff);
                    }
                    if let Some(dst_off) = rule.dst_utoff {
                        if !candidates.contains(&dst_off) {
                            candidates.push(dst_off);
                        }
                    }
                }
                let mut earliest_utc: Option<i64> = None;
                for off in candidates {
                    let Some(u) = local_sec.checked_sub(off as i64) else {
                        continue;
                    };
                    if zone.offset_at_utc(u) == off {
                        earliest_utc = Some(match earliest_utc {
                            Some(prev) => prev.min(u),
                            None => u,
                        });
                    }
                }
                earliest_utc.and_then(|u| DateTime::from_timestamp(u, 0))
            }
        }
    }
}

fn parse_fixed_offset(raw: &str) -> Option<FixedOffset> {
    let s = raw
        .strip_prefix("UTC")
        .or_else(|| raw.strip_prefix("utc"))
        .or_else(|| raw.strip_prefix("GMT"))
        .or_else(|| raw.strip_prefix("gmt"))
        .unwrap_or(raw);
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1i32, r)
    } else if let Some(r) = s.strip_prefix('-') {
        (-1i32, r)
    } else {
        return None;
    };
    let (h, m) = if let Some((hh, mm)) = rest.split_once(':') {
        if hh.len() != 2 || mm.len() != 2 {
            return None;
        }
        (hh.parse::<i32>().ok()?, mm.parse::<i32>().ok()?)
    } else if rest.len() == 4 {
        (
            rest[..2].parse::<i32>().ok()?,
            rest[2..].parse::<i32>().ok()?,
        )
    } else if rest.len() == 2 {
        (rest.parse::<i32>().ok()?, 0)
    } else {
        return None;
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    FixedOffset::east_opt(sign * (h * 3600 + m * 60))
}

#[derive(Debug, Clone)]
struct TzTransition {
    time: i64,
    utoff: i32,
}

#[derive(Debug, Clone)]
struct TzifZone {
    transitions: Vec<TzTransition>,
    initial_offset: i32,
    footer: Option<PosixTzRule>,
}

impl TzifZone {
    fn load_system_iana(name: &str) -> Result<Self> {
        if name.is_empty()
            || name.starts_with('/')
            || name.contains("..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        {
            bail!("invalid timezone '{}'", name);
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(tzdir) = std::env::var_os("TZDIR") {
            if !tzdir.is_empty() {
                roots.push(PathBuf::from(tzdir));
            }
        }
        roots.push(PathBuf::from("/usr/share/zoneinfo"));
        roots.push(PathBuf::from("/var/db/timezone/zoneinfo"));
        roots.push(PathBuf::from("/etc/zoneinfo"));

        for root in roots {
            let candidate = root.join(name);
            if let Ok(bytes) = std::fs::read(&candidate) {
                return Self::parse(&bytes)
                    .map_err(|e| anyhow!("failed to parse timezone '{}': {}", name, e));
            }
        }
        bail!("unknown or unavailable timezone '{}'", name)
    }

    fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 44 || &data[0..4] != b"TZif" {
            bail!("not a TZif file");
        }
        let version = data[4];
        let read_u32 = |off: usize| -> Result<usize> {
            let slice: [u8; 4] = data
                .get(off..off + 4)
                .ok_or_else(|| anyhow!("truncated TZif header"))?
                .try_into()
                .unwrap();
            Ok(u32::from_be_bytes(slice) as usize)
        };
        let isutcnt1 = read_u32(20)?;
        let isstdcnt1 = read_u32(24)?;
        let leapcnt1 = read_u32(28)?;
        let timecnt1 = read_u32(32)?;
        let typecnt1 = read_u32(36)?;
        let charcnt1 = read_u32(40)?;

        let (block_start, is_64) = if version == b'2' || version == b'3' {
            let v1_body = timecnt1
                .checked_mul(5)
                .and_then(|v| v.checked_add(typecnt1.checked_mul(6)?))
                .and_then(|v| v.checked_add(charcnt1))
                .and_then(|v| v.checked_add(leapcnt1.checked_mul(8)?))
                .and_then(|v| v.checked_add(isstdcnt1))
                .and_then(|v| v.checked_add(isutcnt1))
                .ok_or_else(|| anyhow!("TZif v1 size overflow"))?;
            let h2 = 44 + v1_body;
            if data.get(h2..h2 + 4) != Some(b"TZif") {
                bail!("missing TZif v2/v3 second header");
            }
            (h2, true)
        } else {
            (0, false)
        };

        let isutcnt = read_u32(block_start + 20)?;
        let isstdcnt = read_u32(block_start + 24)?;
        let leapcnt = read_u32(block_start + 28)?;
        let timecnt = read_u32(block_start + 32)?;
        let typecnt = read_u32(block_start + 36)?;
        let charcnt = read_u32(block_start + 40)?;
        if typecnt == 0 {
            bail!("TZif has zero local time types");
        }

        let mut pos = block_start + 44;
        let mut trans_times = Vec::with_capacity(timecnt);
        for _ in 0..timecnt {
            if is_64 {
                let b: [u8; 8] = data
                    .get(pos..pos + 8)
                    .ok_or_else(|| anyhow!("truncated TZif64 transitions"))?
                    .try_into()
                    .unwrap();
                trans_times.push(i64::from_be_bytes(b));
                pos += 8;
            } else {
                let b: [u8; 4] = data
                    .get(pos..pos + 4)
                    .ok_or_else(|| anyhow!("truncated TZif32 transitions"))?
                    .try_into()
                    .unwrap();
                trans_times.push(i32::from_be_bytes(b) as i64);
                pos += 4;
            }
        }

        let type_indices = data
            .get(pos..pos + timecnt)
            .ok_or_else(|| anyhow!("truncated TZif type indices"))?;
        pos += timecnt;

        let mut ttinfos = Vec::with_capacity(typecnt);
        for _ in 0..typecnt {
            let b: [u8; 4] = data
                .get(pos..pos + 4)
                .ok_or_else(|| anyhow!("truncated TZif ttinfo"))?
                .try_into()
                .unwrap();
            let utoff = i32::from_be_bytes(b);
            let is_dst = *data
                .get(pos + 4)
                .ok_or_else(|| anyhow!("truncated TZif ttinfo dst"))?
                != 0;
            ttinfos.push((utoff, is_dst));
            pos += 6;
        }

        let leap_rec_size = if is_64 { 12 } else { 8 };
        pos = pos
            .checked_add(charcnt)
            .and_then(|v| v.checked_add(leapcnt.checked_mul(leap_rec_size)?))
            .and_then(|v| v.checked_add(isstdcnt))
            .and_then(|v| v.checked_add(isutcnt))
            .ok_or_else(|| anyhow!("TZif tail overflow"))?;

        let initial_offset = ttinfos
            .iter()
            .find(|(_, is_dst)| !is_dst)
            .unwrap_or(&ttinfos[0])
            .0;

        let mut transitions = Vec::with_capacity(timecnt);
        for (i, &t) in trans_times.iter().enumerate() {
            let idx = type_indices[i] as usize;
            let (utoff, _) = *ttinfos
                .get(idx)
                .ok_or_else(|| anyhow!("TZif type index out of range"))?;
            transitions.push(TzTransition { time: t, utoff });
        }

        let footer = if is_64 {
            data.get(pos..)
                .and_then(|rest| rest.strip_prefix(b"\n"))
                .and_then(|rest| rest.split(|&b| b == b'\n').next())
                .and_then(|line| std::str::from_utf8(line).ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(PosixTzRule::parse)
        } else {
            None
        };

        Ok(Self {
            transitions,
            initial_offset,
            footer,
        })
    }

    fn offset_at_utc(&self, unix_sec: i64) -> i32 {
        if self.transitions.is_empty() {
            return self
                .footer
                .as_ref()
                .map(|r| r.offset_at_utc(unix_sec))
                .unwrap_or(self.initial_offset);
        }
        if unix_sec < self.transitions[0].time {
            return self.initial_offset;
        }
        if unix_sec >= self.transitions.last().unwrap().time {
            if let Some(ref rule) = self.footer {
                return rule.offset_at_utc(unix_sec);
            }
            return self.transitions.last().unwrap().utoff;
        }
        let idx = self.transitions.partition_point(|t| t.time <= unix_sec);
        self.transitions[idx.saturating_sub(1)].utoff
    }
}

#[derive(Debug, Clone)]
enum PosixDstDate {
    MonthWeekDay { month: u32, week: u32, dow: u32 },
    Julian1(u32), // J1..=J365 (ignores Feb 29)
    Julian0(u32), // 0..=365 (counts Feb 29)
}

#[derive(Debug, Clone)]
struct PosixTransition {
    date: PosixDstDate,
    time_sec: i64,
}

#[derive(Debug, Clone)]
struct PosixTzRule {
    std_utoff: i32,
    dst_utoff: Option<i32>,
    dst_rule: Option<(PosixTransition, PosixTransition)>,
}

impl PosixTzRule {
    fn parse(s: &str) -> Option<Self> {
        let rest = consume_posix_tz_name(s)?;
        let (std_west, rest) = consume_posix_hms(rest)?;
        let std_utoff = -std_west;
        if rest.is_empty() {
            return Some(Self {
                std_utoff,
                dst_utoff: None,
                dst_rule: None,
            });
        }
        let rest = consume_posix_tz_name(rest)?;
        let (dst_utoff, rest) = if rest.starts_with(',') || rest.is_empty() {
            (std_utoff + 3600, rest)
        } else {
            let (dst_west, r) = consume_posix_hms(rest)?;
            (-dst_west, r)
        };
        let rest = rest.strip_prefix(',')?;
        let (start_str, end_str) = rest.split_once(',')?;
        let start = parse_posix_transition(start_str)?;
        let end = parse_posix_transition(end_str)?;
        Some(Self {
            std_utoff,
            dst_utoff: Some(dst_utoff),
            dst_rule: Some((start, end)),
        })
    }

    fn offset_at_utc(&self, unix_sec: i64) -> i32 {
        let (Some(dst_utoff), Some((ref start, ref end))) = (self.dst_utoff, &self.dst_rule) else {
            return self.std_utoff;
        };
        let approx_year = DateTime::from_timestamp(unix_sec + self.std_utoff as i64, 0)
            .map(|dt| dt.year())
            .unwrap_or(1970);
        let start_utc = start.utc_timestamp(approx_year, self.std_utoff);
        let end_utc = end.utc_timestamp(approx_year, dst_utoff);
        let in_dst = if start_utc < end_utc {
            unix_sec >= start_utc && unix_sec < end_utc
        } else {
            unix_sec >= start_utc || unix_sec < end_utc
        };
        if in_dst {
            dst_utoff
        } else {
            self.std_utoff
        }
    }
}

impl PosixTransition {
    fn utc_timestamp(&self, year: i32, offset_before_transition: i32) -> i64 {
        let date = match self.date {
            PosixDstDate::MonthWeekDay { month, week, dow } => {
                let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
                let first_dow = first.weekday().num_days_from_sunday();
                let delta = (dow + 7 - first_dow) % 7;
                let mut day = 1 + delta + (week - 1) * 7;
                let dim = days_in_month(year, month);
                while day > dim {
                    day -= 7;
                }
                NaiveDate::from_ymd_opt(year, month, day).unwrap()
            }
            PosixDstDate::Julian1(n) => {
                let jan1 = NaiveDate::from_ymd_opt(year, 1, 1).unwrap();
                let extra = if is_leap_year(year) && n > 59 { 1 } else { 0 };
                jan1 + Duration::days((n - 1 + extra) as i64)
            }
            PosixDstDate::Julian0(n) => {
                let jan1 = NaiveDate::from_ymd_opt(year, 1, 1).unwrap();
                jan1 + Duration::days(n as i64)
            }
        };
        let midnight_utc = date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        midnight_utc + self.time_sec - offset_before_transition as i64
    }
}

fn consume_posix_tz_name(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('<') {
        let end = rest.find('>')?;
        Some(&rest[end + 1..])
    } else {
        let len = s
            .bytes()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
        if len == 0 {
            return None;
        }
        Some(&s[len..])
    }
}

fn consume_posix_hms(s: &str) -> Option<(i32, &str)> {
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1i32, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1i32, r)
    } else {
        (1i32, s)
    };
    let (h, rest) = consume_uint(rest)?;
    let (m, rest) = if let Some(r) = rest.strip_prefix(':') {
        consume_uint(r)?
    } else {
        (0, rest)
    };
    let (sec, rest) = if let Some(r) = rest.strip_prefix(':') {
        consume_uint(r)?
    } else {
        (0, rest)
    };
    Some((sign * (h as i32 * 3600 + m as i32 * 60 + sec as i32), rest))
}

fn consume_uint(s: &str) -> Option<(u32, &str)> {
    let len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if len == 0 {
        return None;
    }
    let val = s[..len].parse::<u32>().ok()?;
    Some((val, &s[len..]))
}

fn parse_posix_transition(s: &str) -> Option<PosixTransition> {
    let (date_str, time_sec) = if let Some((d, t)) = s.split_once('/') {
        let (sec, rem) = consume_posix_hms(t)?;
        if !rem.is_empty() {
            return None;
        }
        (d, sec as i64)
    } else {
        (s, 2 * 3600)
    };
    let date = if let Some(rest) = date_str.strip_prefix('M') {
        let mut parts = rest.split('.');
        let month = parts.next()?.parse::<u32>().ok()?;
        let week = parts.next()?.parse::<u32>().ok()?;
        let dow = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some()
            || !(1..=12).contains(&month)
            || !(1..=5).contains(&week)
            || dow > 6
        {
            return None;
        }
        PosixDstDate::MonthWeekDay { month, week, dow }
    } else if let Some(rest) = date_str.strip_prefix('J') {
        let n = rest.parse::<u32>().ok()?;
        if !(1..=365).contains(&n) {
            return None;
        }
        PosixDstDate::Julian1(n)
    } else {
        let n = date_str.parse::<u32>().ok()?;
        if n > 365 {
            return None;
        }
        PosixDstDate::Julian0(n)
    };
    Some(PosixTransition { date, time_sec })
}

const MAX_UNTRACKED_PREVIEW_BYTES: usize = 256 * 1024;
const MAX_INDEX_FINGERPRINT_BYTES: usize = 64 * 1024 * 1024;
const MAX_OP_MARKER_BYTES: usize = 64 * 1024;

/// Real Workspace Git inspection & mutation engine with staleness-fingerprint fencing
/// (rejects commit if repository state changed between review and mutation, per APP_DEV_OPERATIONS.md).
pub struct WorkspaceGitEngine;

impl WorkspaceGitEngine {
    pub fn snapshot(repo_dir: &Path) -> Result<WorkspaceGitSnapshot> {
        let branch = git_stdout(repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "HEAD".into());
        let head_oid =
            git_stdout(repo_dir, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unborn".into());
        let git_dir = resolve_git_dir(repo_dir);
        let index_path = resolve_git_index_path(repo_dir, &git_dir);

        let porcelain_raw = git_stdout_raw(
            repo_dir,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?;

        let mut files = Vec::new();
        let mut has_conflicts = false;
        let mut fp_hasher = Sha256::new();
        fp_hasher.update(b"head\0");
        fp_hasher.update(head_oid.as_bytes());
        fp_hasher.update(b"\0branch\0");
        fp_hasher.update(branch.as_bytes());
        fp_hasher.update(b"\0porcelain\0");
        fp_hasher.update((porcelain_raw.len() as u64).to_le_bytes());
        fp_hasher.update(&porcelain_raw);
        fp_hasher.update(b"\0");

        // Hash raw `.git/index` bytes so index/staged changes never collide.
        hash_index_bytes(&mut fp_hasher, &index_path);

        let staged_stats = git_numstat(repo_dir, true);
        let unstaged_stats = git_numstat(repo_dir, false);

        let mut entries = porcelain_raw.split(|&b| b == 0);
        while let Some(entry) = entries.next() {
            if entry.len() < 4 {
                continue;
            }
            let x = entry[0] as char;
            let y = entry[1] as char;
            if x == '!' {
                continue;
            }
            // Do NOT `.trim()` paths: filenames may contain leading/trailing spaces or UTF-8.
            let path = String::from_utf8_lossy(&entry[3..]).into_owned();
            let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
                entries
                    .next()
                    .filter(|b| !b.is_empty())
                    .map(|b| String::from_utf8_lossy(b).into_owned())
            } else {
                None
            };

            // Hash worktree symlink_metadata (len, mtime_ns, file_type) + bounded content for
            // every changed/untracked path (and rename source) so in-place edits invalidate the fence.
            hash_worktree_entry(&mut fp_hasher, repo_dir, &path);
            if let Some(ref orig) = orig_path {
                hash_worktree_entry(&mut fp_hasher, repo_dir, orig);
            }

            let is_conflict = matches!((x, y), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D'));
            if is_conflict {
                has_conflicts = true;
            }

            if x != ' ' && x != '?' {
                let (additions, deletions) = staged_stats.get(&path).copied().unwrap_or((0, 0));
                let diff_preview = if files.len() < 24 {
                    Self::diff(repo_dir, &path, true)
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(6000).collect())
                } else {
                    None
                };
                files.push(WorkspaceGitFile {
                    path: path.clone(),
                    status: git_code_status(x, is_conflict),
                    staged: true,
                    additions,
                    deletions,
                    diff_preview,
                });
            }
            if y != ' ' || x == '?' {
                let (additions, deletions) = unstaged_stats.get(&path).copied().unwrap_or((0, 0));
                let diff_preview = if files.len() < 24 {
                    if x == '?' {
                        read_untracked_preview(repo_dir, &path)
                    } else {
                        Self::diff(repo_dir, &path, false)
                            .ok()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.chars().take(6000).collect())
                    }
                } else {
                    None
                };
                files.push(WorkspaceGitFile {
                    path,
                    status: if x == '?' {
                        "untracked".into()
                    } else {
                        git_code_status(y, is_conflict)
                    },
                    staged: false,
                    additions,
                    deletions,
                    diff_preview,
                });
            }
        }

        // Hash active git operation markers (merge, cherry-pick, revert, rebase).
        hash_git_operation_markers(&mut fp_hasher, &git_dir);

        let status_fingerprint = hex::encode(fp_hasher.finalize());
        Ok(WorkspaceGitSnapshot {
            branch,
            head_oid,
            status_fingerprint,
            files,
            has_conflicts,
        })
    }

    pub fn stage(repo_dir: &Path, path: &str) -> Result<WorkspaceGitSnapshot> {
        git_stdout(repo_dir, &["add", "--", path])?;
        Self::snapshot(repo_dir)
    }

    pub fn unstage(repo_dir: &Path, path: &str) -> Result<WorkspaceGitSnapshot> {
        // Works both on repos with commits and unborn HEAD
        if git_stdout(repo_dir, &["restore", "--staged", "--", path]).is_err() {
            git_stdout(repo_dir, &["rm", "--cached", "--", path])?;
        }
        Self::snapshot(repo_dir)
    }

    pub fn diff(repo_dir: &Path, path: &str, staged: bool) -> Result<String> {
        if staged {
            git_stdout(
                repo_dir,
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--",
                    path,
                ],
            )
        } else {
            git_stdout(
                repo_dir,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--",
                    path,
                ],
            )
        }
    }

    /// Commits ONLY if the current repository fingerprint matches `expected_fingerprint`
    /// and there are no unresolved merge conflicts.
    pub fn commit_fenced(
        repo_dir: &Path,
        message: &str,
        expected_fingerprint: &str,
    ) -> Result<String> {
        let current = Self::snapshot(repo_dir)?;
        if current.has_conflicts {
            bail!("cannot commit while merge conflicts remain unresolved");
        }
        if current.status_fingerprint != expected_fingerprint {
            bail!(
                "repository changed since review (expected {}, actual {}); refresh before committing",
                expected_fingerprint,
                current.status_fingerprint
            );
        }
        if !current.files.iter().any(|f| f.staged) {
            bail!("no staged files to commit");
        }
        git_stdout(repo_dir, &["commit", "-m", message])?;
        git_stdout(repo_dir, &["rev-parse", "HEAD"])
    }
}

fn resolve_git_dir(repo_dir: &Path) -> PathBuf {
    git_stdout(repo_dir, &["rev-parse", "--absolute-git-dir"])
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_dir.join(".git"))
}

fn resolve_git_index_path(repo_dir: &Path, git_dir: &Path) -> PathBuf {
    git_stdout(repo_dir, &["rev-parse", "--git-path", "index"])
        .ok()
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                repo_dir.join(p)
            }
        })
        .unwrap_or_else(|| git_dir.join("index"))
}

fn open_regular_file_nofollow(path: &Path) -> Option<std::fs::File> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.file_type().is_file() {
        return None;
    }
    Some(file)
}

fn read_regular_file_capped(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let file = open_regular_file_nofollow(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn is_safe_repo_rel_path(repo_dir: &Path, rel_path: &str) -> Option<PathBuf> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return None;
    }
    let rel = Path::new(rel_path);
    let mut cur = repo_dir.to_path_buf();
    let mut components = rel.components().peekable();
    while let Some(comp) = components.next() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        cur.push(seg);
        if components.peek().is_some() {
            // Intermediate ancestor must be a real directory (never traverse a symlink out of repo).
            let meta = std::fs::symlink_metadata(&cur).ok()?;
            if !meta.file_type().is_dir() {
                return None;
            }
        }
    }
    Some(cur)
}

fn read_untracked_preview(repo_dir: &Path, rel_path: &str) -> Option<String> {
    let full = is_safe_repo_rel_path(repo_dir, rel_path)?;
    let bytes = read_regular_file_capped(&full, MAX_UNTRACKED_PREVIEW_BYTES)?;
    if bytes.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(e) => {
            // If capped at MAX_UNTRACKED_PREVIEW_BYTES right in the middle of a multi-byte UTF-8
            // codepoint, keep the valid prefix; otherwise treat as binary.
            if e.error_len().is_none() && e.valid_up_to() > 0 {
                std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?
            } else {
                return None;
            }
        }
    };
    let preview: String = text
        .lines()
        .take(80)
        .map(|l| format!("+{}", l))
        .collect::<Vec<_>>()
        .join("\n");
    Some(preview.chars().take(6000).collect())
}

fn hash_index_bytes(hasher: &mut Sha256, index_path: &Path) {
    hasher.update(b"index\0");
    if let Some(bytes) = read_regular_file_capped(index_path, MAX_INDEX_FINGERPRINT_BYTES) {
        hasher.update(b"present\0");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    } else {
        hasher.update(b"missing\0");
    }
}

fn hash_worktree_entry(hasher: &mut Sha256, repo_dir: &Path, rel_path: &str) {
    hasher.update(b"wt\0");
    hasher.update((rel_path.len() as u64).to_le_bytes());
    hasher.update(rel_path.as_bytes());
    hasher.update(b"\0");

    let Some(full) = is_safe_repo_rel_path(repo_dir, rel_path) else {
        hasher.update(b"unsafe\0");
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        hasher.update(b"missing\0");
        return;
    };
    let ft = meta.file_type();
    let kind_tag: &[u8] = if ft.is_symlink() {
        b"symlink"
    } else if ft.is_file() {
        b"file"
    } else if ft.is_dir() {
        b"dir"
    } else {
        b"other"
    };
    hasher.update(kind_tag);
    hasher.update(b"\0");
    hasher.update(meta.len().to_le_bytes());
    if let Ok(mtime) = meta.modified() {
        match mtime.duration_since(UNIX_EPOCH) {
            Ok(dur) => {
                hasher.update(b"+");
                hasher.update(dur.as_nanos().to_le_bytes());
            }
            Err(err) => {
                hasher.update(b"-");
                hasher.update(err.duration().as_nanos().to_le_bytes());
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hasher.update(meta.mode().to_le_bytes());
        hasher.update(meta.ino().to_le_bytes());
        hasher.update(meta.mtime().to_le_bytes());
        hasher.update(meta.mtime_nsec().to_le_bytes());
        hasher.update(meta.ctime().to_le_bytes());
        hasher.update(meta.ctime_nsec().to_le_bytes());
    }
    if ft.is_symlink() {
        if let Ok(target) = std::fs::read_link(&full) {
            let s = target.to_string_lossy();
            hasher.update(b"link\0");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
    } else if ft.is_file() && meta.len() <= MAX_UNTRACKED_PREVIEW_BYTES as u64 {
        // Also hash bounded file content so same-length overwrites inside the same filesystem
        // mtime tick still invalidate `status_fingerprint`.
        if let Some(bytes) = read_regular_file_capped(&full, MAX_UNTRACKED_PREVIEW_BYTES) {
            hasher.update(b"body\0");
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
    }
}

fn hash_git_operation_markers(hasher: &mut Sha256, git_dir: &Path) {
    hasher.update(b"ops\0");
    const MARKERS: &[&str] = &[
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
    ];
    for marker in MARKERS {
        hasher.update(marker.as_bytes());
        hasher.update(b"\0");
        let path = git_dir.join(marker);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_dir() {
                    hasher.update(b"dir\0");
                    for sub in [
                        "head-name",
                        "onto",
                        "msgnum",
                        "end",
                        "next",
                        "last",
                        "git-rebase-todo",
                        "done",
                    ] {
                        let sub_path = path.join(sub);
                        if let Some(bytes) =
                            read_regular_file_capped(&sub_path, MAX_OP_MARKER_BYTES)
                        {
                            hasher.update(sub.as_bytes());
                            hasher.update(b"\0");
                            hasher.update((bytes.len() as u64).to_le_bytes());
                            hasher.update(&bytes);
                        }
                    }
                } else if ft.is_file() {
                    hasher.update(b"file\0");
                    if let Some(bytes) = read_regular_file_capped(&path, MAX_OP_MARKER_BYTES) {
                        hasher.update((bytes.len() as u64).to_le_bytes());
                        hasher.update(&bytes);
                    }
                } else {
                    hasher.update(b"other\0");
                }
            }
            Err(_) => {
                hasher.update(b"absent\0");
            }
        }
    }
}

fn git_code_status(code: char, conflict: bool) -> String {
    if conflict {
        return "conflicted".into();
    }
    match code {
        'A' => "added".into(),
        'D' => "deleted".into(),
        'R' => "renamed".into(),
        'C' => "copied".into(),
        _ => "modified".into(),
    }
}

fn git_numstat(repo_dir: &Path, staged: bool) -> HashMap<String, (usize, usize)> {
    let args: &[&str] = if staged {
        &[
            "diff",
            "--cached",
            "--numstat",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
        ]
    } else {
        &["diff", "--numstat", "-z", "--no-ext-diff", "--no-textconv"]
    };
    let mut map = HashMap::new();
    if let Ok(raw) = git_stdout_raw(repo_dir, args) {
        let mut parts = raw.split(|&b| b == 0);
        while let Some(entry) = parts.next() {
            if entry.is_empty() {
                continue;
            }
            let mut cols = entry.splitn(3, |&b| b == b'\t');
            let Some(add_b) = cols.next() else { continue };
            let Some(del_b) = cols.next() else { continue };
            let Some(path_b) = cols.next() else { continue };
            let add = std::str::from_utf8(add_b)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let del = std::str::from_utf8(del_b)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let path = if path_b.is_empty() {
                // Rename/copy format in `git diff --numstat -z`: `<add>\t<del>\t\0<old>\0<new>\0`
                let _old = parts.next();
                match parts.next() {
                    Some(new_b) if !new_b.is_empty() => {
                        String::from_utf8_lossy(new_b).into_owned()
                    }
                    _ => continue,
                }
            } else {
                String::from_utf8_lossy(path_b).into_owned()
            };
            map.insert(path, (add, del));
        }
    }
    map
}

fn git_stdout_raw(repo_dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    #[cfg(windows)]
    const NULL_HOOKS_PATH: &str = "core.hooksPath=NUL";
    #[cfg(not(windows))]
    const NULL_HOOKS_PATH: &str = "core.hooksPath=/dev/null";

    let out = Command::new("git")
        .current_dir(repo_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            NULL_HOOKS_PATH,
            "-c",
            "core.untrackedCache=false",
            "-c",
            "gc.auto=0",
            "-c",
            "credential.interactive=false",
            "-c",
            "core.pager=cat",
        ])
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn git_stdout(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let raw = git_stdout_raw(repo_dir, args)?;
    Ok(String::from_utf8_lossy(&raw)
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

/// Real Ed25519 + X25519 identity for AgentsDock Secure Peer v1 pairing & invitation proof.
pub struct SecurePeerIdentity {
    signing_key: SigningKey,
    x25519_secret: X25519Secret,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SignedPeerInvite {
    pub version: u8,
    pub peer_id: String,
    pub endpoint: String,
    pub ed25519_pub_hex: String,
    pub x25519_pub_hex: String,
    pub nonce_hex: String,
    pub signature_hex: String,
}

impl SecurePeerIdentity {
    pub fn generate() -> Self {
        let mut csprng = OsRng;
        let signing_key = SigningKey::generate(&mut csprng);
        let x25519_secret = X25519Secret::random_from_rng(csprng);
        Self {
            signing_key,
            x25519_secret,
        }
    }

    pub fn peer_id(&self) -> String {
        let digest = Sha256::digest(self.signing_key.verifying_key().as_bytes());
        format!("peer_{}", hex::encode(&digest[..12]))
    }

    pub fn ed25519_pub_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().as_bytes())
    }

    pub fn x25519_pub_hex(&self) -> String {
        hex::encode(X25519Public::from(&self.x25519_secret).as_bytes())
    }

    pub fn create_signed_invite(&self, endpoint: &str) -> SignedPeerInvite {
        let nonce_hex = hex::encode(uuid::Uuid::new_v4().as_bytes());
        let ed_pub = self.ed25519_pub_hex();
        let x_pub = self.x25519_pub_hex();
        let peer_id = self.peer_id();
        let canonical = format!("v1|{}|{}|{}|{}|{}", peer_id, endpoint, ed_pub, x_pub, nonce_hex);
        let sig = self.signing_key.sign(canonical.as_bytes());
        SignedPeerInvite {
            version: 1,
            peer_id,
            endpoint: endpoint.to_string(),
            ed25519_pub_hex: ed_pub,
            x25519_pub_hex: x_pub,
            nonce_hex,
            signature_hex: hex::encode(sig.to_bytes()),
        }
    }

    pub fn verify_invite(invite: &SignedPeerInvite) -> Result<()> {
        if invite.version != 1 {
            bail!("unsupported invite version {}", invite.version);
        }
        let pub_bytes: [u8; 32] = hex::decode(&invite.ed25519_pub_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid ed25519 pubkey length"))?;
        let sig_bytes: [u8; 64] = hex::decode(&invite.signature_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid signature length"))?;
        let vk = VerifyingKey::from_bytes(&pub_bytes)?;
        let expected_id = format!("peer_{}", hex::encode(&Sha256::digest(vk.as_bytes())[..12]));
        if expected_id != invite.peer_id {
            bail!("peer_id does not match ed25519 public key");
        }
        let canonical = format!(
            "v1|{}|{}|{}|{}|{}",
            invite.peer_id,
            invite.endpoint,
            invite.ed25519_pub_hex,
            invite.x25519_pub_hex,
            invite.nonce_hex
        );
        vk.verify(canonical.as_bytes(), &Signature::from_bytes(&sig_bytes))?;
        Ok(())
    }

    pub fn shared_secret_hex(&self, peer_x25519_pub_hex: &str) -> Result<String> {
        let bytes: [u8; 32] = hex::decode(peer_x25519_pub_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid x25519 pubkey length"))?;
        let peer_pub = X25519Public::from(bytes);
        let shared = self.x25519_secret.diffie_hellman(&peer_pub);
        Ok(hex::encode(shared.as_bytes()))
    }
}

// ============================================================================
// Chat Export Engine (Markdown, CSP-Hardened HTML, JSONL)
// ============================================================================

fn is_export_hidden_event(ev: &Event) -> bool {
    crate::timeline::is_internal_hidden_event(ev)
        || ev.server_internal
        || ev.event_type == "_event_sequence_checkpoint"
}

/// Merges consecutive streamed `assistant_text` delta chunks (`delta == Some(true)`)
/// sharing the same `(run_id, item_id)` into a single `assistant_text` event
/// (matching `server/agent_server.py::merge_streamed_text`).
pub fn merge_streamed_text(events: &[Event]) -> Vec<Event> {
    let mut out = Vec::with_capacity(events.len());
    let mut merged: Option<Event> = None;

    for ev in events {
        let is_stream_delta = (ev.event_type == "assistant_text" && ev.delta == Some(true))
            || ev.event_type == "assistant_delta";
        if is_stream_delta {
            let chunk = ev.text.as_deref().unwrap_or("");
            if let Some(ref mut cur) = merged {
                if cur.run_id == ev.run_id && cur.item_id == ev.item_id {
                    let mut cur_merged = crate::timeline::event_merged_through_seq(cur);
                    crate::timeline::merge_delta_text(
                        cur.text.get_or_insert_with(String::new),
                        cur.seq,
                        &mut cur_merged,
                        ev.seq,
                        crate::timeline::event_merged_through_seq(ev),
                        chunk,
                    );
                    if let Some(through) = cur_merged {
                        cur.extra
                            .insert("merged_through_seq".into(), serde_json::json!(through));
                    }
                    continue;
                }
            }
            if let Some(prev) = merged.take() {
                out.push(prev);
            }
            let mut cloned = ev.clone();
            cloned.event_type = "assistant_text".into();
            cloned.text = Some(chunk.to_string());
            merged = Some(cloned);
        } else {
            if let Some(prev) = merged.take() {
                out.push(prev);
            }
            out.push(ev.clone());
        }
    }
    if let Some(prev) = merged {
        out.push(prev);
    }
    out
}

fn extract_tool_name(ev: &Event) -> String {
    ev.tool
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| ev.tool_name.as_deref().filter(|s| !s.is_empty()))
        .or_else(|| ev.tool_id.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or("tool")
        .to_string()
}

fn extract_tool_input_text(ev: &Event) -> Option<String> {
    let val = ev
        .tool_input
        .as_ref()
        .or_else(|| ev.tool.as_ref().and_then(|v| v.get("input")))?;
    if val.is_null() {
        return None;
    }
    match val {
        serde_json::Value::String(s) => (!s.is_empty()).then(|| s.clone()),
        other => serde_json::to_string_pretty(other).ok(),
    }
}

fn extract_tool_output_text(ev: &Event) -> String {
    if let Some(ref s) = ev.output {
        return s.clone();
    }
    if let Some(val) = ev.tool.as_ref().and_then(|v| {
        v.get("output")
            .or_else(|| v.get("result"))
            .or_else(|| v.get("error"))
    }) {
        if let Some(s) = val.as_str() {
            return s.to_string();
        }
        if !val.is_null() {
            return val.to_string();
        }
    }
    if let Some(ref b) = ev.output_blob {
        return format!(
            "{}\n... [{} bytes] ...\n{}",
            b.head_preview, b.byte_size, b.tail_preview
        );
    }
    ev.result_text
        .clone()
        .or_else(|| ev.message.clone())
        .or_else(|| ev.text.clone())
        .unwrap_or_default()
}

fn markdown_code_fence(body: &str) -> String {
    let mut max_run = 0usize;
    let mut cur_run = 0usize;
    for b in body.bytes() {
        if b == b'`' {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn format_fenced_code_block(body: &str) -> String {
    let fence = markdown_code_fence(body);
    if body.is_empty() {
        format!("{fence}\n{fence}")
    } else if body.ends_with('\n') {
        format!("{fence}\n{body}{fence}")
    } else {
        format!("{fence}\n{body}\n{fence}")
    }
}

fn markdown_inline_code(text: &str) -> String {
    let mut max_run = 0usize;
    let mut cur_run = 0usize;
    for b in text.bytes() {
        if b == b'`' {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 0;
        }
    }
    let delim = "`".repeat(max_run + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{delim} {text} {delim}")
    } else {
        format!("{delim}{text}{delim}")
    }
}

fn extract_cross_chat_export<'a>(ev: &'a Event) -> (&'a str, &'a str) {
    let et = ev.event_type.as_str();
    let incoming = et == "cross_chat_incoming"
        || et.ends_with("_received")
        || et.ends_with("_incoming")
        || ev.extra.get("direction").and_then(|v| v.as_str()) == Some("incoming")
        || (!ev.session_id.is_empty()
            && ev.target_session_id.as_deref() == Some(ev.session_id.as_str())
            && ev.source_session_id.as_deref() != Some(ev.session_id.as_str())
            && et != "chat_conversation_message_registered");
    let peer = if incoming {
        ev.source_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(ev.source_session_id.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("Peer chat")
    } else {
        ev.target_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(ev.target_session_id.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("Peer chat")
    };
    let preview = ev
        .extra
        .get("handoff_preview")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            ev.extra
                .get("message_body")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| ev.text.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            ev.extra
                .get("summary")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            ev.extra
                .get("digest")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            ev.extra
                .get("body")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| ev.message.as_deref().filter(|s| !s.trim().is_empty()))
        .unwrap_or("");
    (peer, preview)
}

fn format_route_audit_export(ev: &Event) -> String {
    if let Some(msg) = ev.message.as_deref().filter(|s| !s.trim().is_empty()) {
        return msg.to_string();
    }
    let target = ev
        .target_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ev.extra
                .get("alias")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    match (ev.event_type.as_str(), target) {
        ("agent_handoff_route_created", Some(t)) => format!("Cross-chat route created for {t}"),
        ("agent_handoff_route_updated", Some(t)) => format!("Cross-chat route updated for {t}"),
        ("agent_handoff_route_deleted", Some(t)) => format!("Cross-chat route removed for {t}"),
        ("agent_handoff_route_created", None) => "Cross-chat route created".into(),
        ("agent_handoff_route_updated", None) => "Cross-chat route updated".into(),
        ("agent_handoff_route_deleted", None) => "Cross-chat route removed".into(),
        ("agent_handoff_chat_archived", Some(t)) => format!("Linked chat archived: {t}"),
        _ => ev.event_type.clone(),
    }
}

pub fn export_session_markdown(session: &Session, events: &[Event]) -> String {
    let mut out = format!(
        "# {}\n\n- Session: `{}`\n- Backend: `{}`\n\n---\n\n",
        session.title,
        session.id,
        session.backend.as_str()
    );
    let visible: Vec<Event> = events
        .iter()
        .filter(|ev| !is_export_hidden_event(ev))
        .cloned()
        .collect();
    let merged = merge_streamed_text(&visible);

    for ev in &merged {
        match ev.event_type.as_str() {
            "turn_started" | "user_message" => {
                if let Some(ref p) = ev.prompt {
                    if !p.is_empty() {
                        out.push_str(&format!("## User ({})\n\n{}\n\n", ev.ts, p));
                    }
                }
            }
            "assistant_text" | "assistant_message" | "result" => {
                if let Some(t) = ev.text.as_deref().or(ev.result_text.as_deref()) {
                    if !t.is_empty() {
                        out.push_str(&format!("## Assistant ({})\n\n{}\n\n", ev.ts, t));
                    }
                }
            }
            "tool_started" | "tool_use" | "tool_call" => {
                let name = extract_tool_name(ev);
                out.push_str(&format!("### Tool: {}\n\n", markdown_inline_code(&name)));
                if let Some(input) = extract_tool_input_text(ev) {
                    out.push_str(&format!("{}\n\n", format_fenced_code_block(&input)));
                }
            }
            "tool_finished" | "tool_failed" | "tool_rejected" | "tool_result" => {
                let name = extract_tool_name(ev);
                let suffix = match ev.event_type.as_str() {
                    "tool_failed" => " (failed)".to_string(),
                    "tool_rejected" => " (rejected)".to_string(),
                    _ if ev.is_error == Some(true) => " (failed)".to_string(),
                    _ => match ev.exit_code {
                        Some(code) if code != 0 => format!(" (exit {})", code),
                        _ => String::new(),
                    },
                };
                let body = extract_tool_output_text(ev);
                out.push_str(&format!(
                    "### Tool: {}{}\n\n{}\n\n",
                    markdown_inline_code(&name),
                    suffix,
                    format_fenced_code_block(&body)
                ));
            }
            et if et.starts_with("cross_chat_")
                || et.starts_with("chat_conversation_message_")
                || et.starts_with("handoff_digest_") =>
            {
                let (peer, preview) = extract_cross_chat_export(ev);
                if preview.is_empty() {
                    out.push_str(&format!("## Cross-Chat ({}, {})\n\n", peer, ev.ts));
                } else {
                    out.push_str(&format!(
                        "## Cross-Chat ({}, {})\n\n{}\n\n",
                        peer, ev.ts, preview
                    ));
                }
            }
            et if et.starts_with("agent_handoff_route_") || et == "agent_handoff_chat_archived" => {
                let msg = format_route_audit_export(ev);
                out.push_str(&format!("**Route ({}):** {}\n\n", ev.ts, msg));
            }
            "error" => {
                if let Some(msg) = ev.message.as_deref().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("**Error ({}):** {}\n\n", ev.ts, msg));
                }
            }
            _ => {}
        }
    }
    out
}

pub fn export_session_html(session: &Session, events: &[Event]) -> String {
    let visible: Vec<Event> = events
        .iter()
        .filter(|ev| !is_export_hidden_event(ev))
        .cloned()
        .collect();
    let merged = merge_streamed_text(&visible);

    let mut parts = Vec::new();
    for ev in &merged {
        match ev.event_type.as_str() {
            "turn_started" | "user_message" => {
                if let Some(ref p) = ev.prompt {
                    if !p.is_empty() {
                        parts.push(format!(
                            "<article class=\"user\"><h3>User</h3><pre>{}</pre></article>",
                            escape_html(p)
                        ));
                    }
                }
            }
            "assistant_text" | "assistant_message" | "result" => {
                if let Some(t) = ev.text.as_deref().or(ev.result_text.as_deref()) {
                    if !t.is_empty() {
                        parts.push(format!(
                            "<article class=\"assistant\"><h3>Assistant</h3><div>{}</div></article>",
                            escape_html(t)
                        ));
                    }
                }
            }
            "reasoning" | "thinking" | "reasoning_summary" | "reasoning_summary_stream" => {
                let body = ev
                    .text
                    .as_deref()
                    .or(ev.message.as_deref())
                    .unwrap_or("");
                if !body.trim().is_empty() {
                    parts.push(format!(
                        "<details class=\"reasoning\"><summary>Reasoning</summary><pre>{}</pre></details>",
                        escape_html(body)
                    ));
                }
            }
            "tool_started" | "tool_use" | "tool_call" => {
                let name = extract_tool_name(ev);
                if let Some(input) = extract_tool_input_text(ev) {
                    parts.push(format!(
                        "<article class=\"tool\"><h3>Tool: <code>{}</code></h3><pre>{}</pre></article>",
                        escape_html(&name),
                        escape_html(&input)
                    ));
                } else {
                    parts.push(format!(
                        "<article class=\"tool\"><h3>Tool: <code>{}</code></h3></article>",
                        escape_html(&name)
                    ));
                }
            }
            "tool_finished" | "tool_failed" | "tool_rejected" | "tool_result" => {
                let name = extract_tool_name(ev);
                let status = match ev.event_type.as_str() {
                    "tool_failed" => "failed",
                    "tool_rejected" => "rejected",
                    _ if ev.is_error == Some(true) => "failed",
                    _ => "finished",
                };
                let body = extract_tool_output_text(ev);
                parts.push(format!(
                    "<article class=\"tool tool-{status}\"><h3>Tool: <code>{}</code> ({status})</h3><pre>{}</pre></article>",
                    escape_html(&name),
                    escape_html(&body)
                ));
            }
            et if et.starts_with("cross_chat_")
                || et.starts_with("chat_conversation_message_")
                || et.starts_with("handoff_digest_") =>
            {
                let (peer, preview) = extract_cross_chat_export(ev);
                parts.push(format!(
                    "<article class=\"cross-chat\"><h3>Cross-Chat ({})</h3><pre>{}</pre></article>",
                    escape_html(peer),
                    escape_html(preview)
                ));
            }
            et if et.starts_with("agent_handoff_route_") || et == "agent_handoff_chat_archived" => {
                let msg = format_route_audit_export(ev);
                parts.push(format!(
                    "<article class=\"cross-chat\"><h3>Agent Route</h3><pre>{}</pre></article>",
                    escape_html(&msg)
                ));
            }
            "error" => {
                if let Some(msg) = ev.message.as_deref().filter(|s| !s.is_empty()) {
                    parts.push(format!(
                        "<article class=\"error\"><h3>Error</h3><pre>{}</pre></article>",
                        escape_html(msg)
                    ));
                }
            }
            _ => {}
        }
    }
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:\"><title>{}</title><style>body{{background:#2f343e;color:#dce0e5;font-family:system-ui,sans-serif;max-width:850px;margin:24px auto;padding:0 20px}}article.user{{background:#282c33;border:1px solid #464b57;border-radius:6px;padding:12px;margin:12px 0}}article.assistant,article.tool,article.cross-chat,article.error,details.reasoning{{border:1px solid #464b57;border-radius:6px;padding:10px 12px;margin:12px 0}}article.error{{border-color:#dc2626}}pre{{white-space:pre-wrap;overflow-wrap:anywhere}}</style></head><body><h1>{}</h1>{}</body></html>\n",
        escape_html(&session.title),
        escape_html(&session.title),
        parts.join("\n")
    )
}

pub fn export_session_jsonl(events: &[Event]) -> String {
    events
        .iter()
        .filter(|ev| !is_export_hidden_event(ev))
        .filter_map(|e| serde_json::to_string(e).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

    #[test]
    fn session_sorting_folder_order_and_cron_next_run() {
        let mut list = vec![
            Session {
                id: "s_arch".into(),
                title: "Archived".into(),
                archived: true,
                folder: Some("Alpha".into()),
                ..Default::default()
            },
            Session {
                id: "s_b".into(),
                title: "B".into(),
                folder: Some("Beta".into()),
                ..Default::default()
            },
            Session {
                id: "s_pin".into(),
                title: "Pinned".into(),
                pinned: true,
                folder: Some("Beta".into()),
                ..Default::default()
            },
            Session {
                id: "s_a".into(),
                title: "A".into(),
                folder: Some("Alpha".into()),
                ..Default::default()
            },
        ];
        sort_sessions(&mut list, &["Beta".into(), "Alpha".into()]);
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["s_pin", "s_b", "s_a", "s_arch"]);

        let now = Utc::now();
        let next = parse_and_next_cron("*/5 * * * *", now).unwrap();
        assert!(next > now);
    }

    #[test]
    fn secure_peer_ed25519_invite_and_ecdh_shared_secret() {
        let alice = SecurePeerIdentity::generate();
        let bob = SecurePeerIdentity::generate();
        let invite = alice.create_signed_invite("quic://100.64.0.1:7851");
        SecurePeerIdentity::verify_invite(&invite).unwrap();

        let mut tampered = invite.clone();
        tampered.endpoint = "quic://evil.example:7851".into();
        assert!(SecurePeerIdentity::verify_invite(&tampered).is_err());

        let s1 = alice.shared_secret_hex(&bob.x25519_pub_hex()).unwrap();
        let s2 = bob.shared_secret_hex(&alice.x25519_pub_hex()).unwrap();
        assert_eq!(s1, s2);
    }

    #[test]
    fn workspace_git_staleness_guard_blocks_unreviewed_commit() {
        let dir = tempfile::tempdir().unwrap();
        git_stdout(dir.path(), &["init"]).unwrap();
        git_stdout(dir.path(), &["config", "user.email", "test@agentsdock.local"]).unwrap();
        git_stdout(dir.path(), &["config", "user.name", "Tester"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();

        let snap1 = WorkspaceGitEngine::stage(dir.path(), "a.txt").unwrap();
        // Modify working tree AFTER review without refreshing fingerprint
        std::fs::write(dir.path().join("b.txt"), "unreviewed\n").unwrap();
        assert!(WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "stale commit",
            &snap1.status_fingerprint
        )
        .is_err());

        // Refresh fingerprint -> commit succeeds
        let snap2 = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        let oid = WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "reviewed commit",
            &snap2.status_fingerprint,
        )
        .unwrap();
        assert_eq!(oid.len(), 40);
    }

    #[test]
    fn export_html_escapes_script_and_sets_strict_csp() {
        let s = Session {
            id: "s1".into(),
            title: "<script>alert(1)</script>".into(),
            backend: Backend::Claude,
            ..Default::default()
        };
        let html = export_session_html(&s, &[]);
        assert!(html.contains("Content-Security-Policy"));
        assert!(!html.contains("<script>alert(1)</script>"));
    }

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(hh, mm, ss)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn posix_cron_weekdays_sunday_and_6_field_seconds() {
        // 2026-12-04 is Friday; 2026-12-05 Sat; 2026-12-06 Sun; 2026-12-07 Mon
        // "0 9 * * 1-5" must fire Monday..Friday (NEVER Sunday!)
        let fri_after = utc(2026, 12, 4, 10, 0, 0);
        let mon = parse_and_next_cron("0 9 * * 1-5", fri_after).unwrap();
        assert_eq!(mon, utc(2026, 12, 7, 9, 0, 0));
        assert_eq!(mon.weekday(), chrono::Weekday::Mon);

        // Walk 5 consecutive firings: Mon, Tue, Wed, Thu, Fri
        let mut cursor = fri_after;
        let mut days = Vec::new();
        for _ in 0..5 {
            cursor = parse_and_next_cron("0 9 * * 1-5", cursor).unwrap();
            days.push(cursor.weekday());
        }
        assert_eq!(
            days,
            vec![
                chrono::Weekday::Mon,
                chrono::Weekday::Tue,
                chrono::Weekday::Wed,
                chrono::Weekday::Thu,
                chrono::Weekday::Fri,
            ]
        );
        // Next after Friday must skip Saturday & Sunday and land on next Monday
        let next_mon = parse_and_next_cron("0 9 * * 1-5", cursor).unwrap();
        assert_eq!(next_mon, utc(2026, 12, 14, 9, 0, 0));

        // Both 0 and 7 mean Sunday in POSIX cron
        let sat = utc(2026, 12, 5, 10, 0, 0);
        let sun_0 = parse_and_next_cron("0 9 * * 0", sat).unwrap();
        let sun_7 = parse_and_next_cron("0 9 * * 7", sat).unwrap();
        let sun_name = parse_and_next_cron("0 9 * * sun", sat).unwrap();
        assert_eq!(sun_0, utc(2026, 12, 6, 9, 0, 0));
        assert_eq!(sun_7, sun_0);
        assert_eq!(sun_name, sun_0);

        // Case-insensitive month & weekday names + FRI-SUN wrap
        let fri_sun = parse_and_next_cron("0 9 * dec fri-sun", utc(2026, 12, 5, 10, 0, 0)).unwrap();
        assert_eq!(fri_sun, utc(2026, 12, 6, 9, 0, 0));

        // 6-field (second_at_beginning=True): "30 0 9 * * 1" -> Monday 09:00:30
        let mon_start = utc(2026, 12, 7, 9, 0, 0);
        let six_field = parse_and_next_cron("30 0 9 * * 1", mon_start).unwrap();
        assert_eq!(six_field, utc(2026, 12, 7, 9, 0, 30));

        // POSIX dom/dow OR semantics: 15th OR Monday
        // 2026-12-06 is Sunday; Dec 7 is Monday, Dec 14 is Monday, Dec 15 is Tuesday (dom match!)
        let mut or_cur = utc(2026, 12, 6, 10, 0, 0);
        let first = parse_and_next_cron("0 9 15 * 1", or_cur).unwrap();
        assert_eq!(first, utc(2026, 12, 7, 9, 0, 0));
        or_cur = parse_and_next_cron("0 9 15 * 1", first).unwrap();
        assert_eq!(or_cur, utc(2026, 12, 14, 9, 0, 0));
        let third = parse_and_next_cron("0 9 15 * 1", or_cur).unwrap();
        assert_eq!(third, utc(2026, 12, 15, 9, 0, 0));
    }

    #[test]
    fn posix_cron_hashed_fields_and_timezones_with_dst() {
        let base = utc(2026, 1, 1, 0, 0, 0);
        // Deterministic H and H(a-b)
        let a1 = parse_and_next_cron_in_tz("H H(10-14) * * *", base, Some("UTC"), Some("job_alpha"))
            .unwrap();
        let a2 = parse_and_next_cron_in_tz("H H(10-14) * * *", base, Some("UTC"), Some("job_alpha"))
            .unwrap();
        assert_eq!(a1, a2);
        assert!((10..=14).contains(&a1.hour()));

        // Different seeds produce deterministic schedules; verify H/15 steps cleanly
        let stepped =
            parse_and_next_cron_in_tz("H/15 * * * *", base, Some("UTC"), Some("job_step")).unwrap();
        let stepped2 =
            parse_and_next_cron_in_tz("H/15 * * * *", stepped, Some("UTC"), Some("job_step"))
                .unwrap();
        assert_eq!((stepped2 - stepped).num_minutes(), 15);

        // Fixed offset timezone: 09:00 +08:00 == 01:00 UTC
        let tz_fixed = parse_and_next_cron_in_tz(
            "0 9 * * *",
            utc(2026, 1, 1, 0, 30, 0),
            Some("+08:00"),
            None,
        )
        .unwrap();
        assert_eq!(tz_fixed, utc(2026, 1, 1, 1, 0, 0));

        // IANA timezone + DST spring-forward gap + fall-back fold skip
        if Path::new("/usr/share/zoneinfo/America/New_York").exists() {
            // 2026-03-08 02:00 EST -> 03:00 EDT; 02:30 does not exist!
            // Must skip 2026-03-08 and fire 2026-03-09 02:30 EDT (= 06:30 UTC).
            let before_gap = utc(2026, 3, 8, 6, 0, 0); // 01:00 EST
            let next_after_gap = parse_and_next_cron_in_tz(
                "30 2 * * *",
                before_gap,
                Some("America/New_York"),
                None,
            )
            .unwrap();
            assert_eq!(next_after_gap, utc(2026, 3, 9, 6, 30, 0));

            // 2026-11-01 fall-back: 01:30 EDT = 05:30 UTC (fold=0), 01:30 EST = 06:30 UTC (fold=1).
            let before_fall = utc(2026, 11, 1, 5, 0, 0); // 01:00 EDT
            let fold0 = parse_and_next_cron_in_tz(
                "30 1 * * *",
                before_fall,
                Some("America/New_York"),
                None,
            )
            .unwrap();
            assert_eq!(fold0, utc(2026, 11, 1, 5, 30, 0));
            // Calling again right after fold=0 must NOT double-fire at fold=1 (06:30 UTC);
            // it must advance to 2026-11-02 01:30 EST (= 06:30 UTC next day).
            let next_day = parse_and_next_cron_in_tz(
                "30 1 * * *",
                fold0,
                Some("America/New_York"),
                None,
            )
            .unwrap();
            assert_eq!(next_day, utc(2026, 11, 2, 6, 30, 0));
        }

        // Leap day & error cases
        assert_eq!(
            parse_and_next_cron("0 0 29 2 *", utc(2025, 1, 1, 0, 0, 0)).unwrap(),
            utc(2028, 2, 29, 0, 0, 0)
        );
        assert!(parse_and_next_cron("0 0 30 2 *", base).is_err());
        assert!(parse_and_next_cron("0 9 * * 8", base).is_err());
        assert!(parse_and_next_cron("R * * * *", base).is_err());
        assert!(parse_and_next_cron("*/0 * * * *", base).is_err());
        assert!(parse_and_next_cron_in_tz("0 9 * * *", base, Some("../etc/passwd"), None).is_err());
    }

    #[test]
    fn workspace_git_porcelain_z_renames_spaces_utf8_fingerprint_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret_path = outside.path().join("secret.txt");
        std::fs::write(&secret_path, "TOP_SECRET_OUTSIDE_REPO\n").unwrap();

        git_stdout(dir.path(), &["init"]).unwrap();
        git_stdout(dir.path(), &["config", "user.email", "test@agentsdock.local"]).unwrap();
        git_stdout(dir.path(), &["config", "user.name", "Tester"]).unwrap();

        // Install a failing pre-commit hook, failing external diff driver, and failing fsmonitor
        // to verify `-c core.hooksPath=/dev/null`, `-c core.fsmonitor=false`, and `--no-ext-diff`.
        git_stdout(dir.path(), &["config", "diff.external", "false"]).unwrap();
        git_stdout(dir.path(), &["config", "core.fsmonitor", "/nonexistent/evil-fsmonitor"])
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hook = dir.path().join(".git/hooks/pre-commit");
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let spaced = "file with spaces .txt";
        let trailing_space = "trailing space ";
        let utf8_name = "日本語 ファイル.txt";
        let orig_name = "old name.txt";
        let renamed_name = "new name .txt";

        std::fs::write(dir.path().join(orig_name), "line1\nline2\n").unwrap();
        std::fs::write(dir.path().join("tracked.txt"), "v1\n").unwrap();
        git_stdout(dir.path(), &["add", "--", orig_name, "tracked.txt"]).unwrap();
        let init_snap = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        let first_oid = WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "initial",
            &init_snap.status_fingerprint,
        )
        .unwrap();
        assert_eq!(first_oid.len(), 40);

        // Create files with spaces, actual trailing space, non-ASCII UTF-8, and >256 KiB untracked file
        std::fs::write(dir.path().join(spaced), "spaced body\n").unwrap();
        std::fs::write(dir.path().join(trailing_space), "trailing body\n").unwrap();
        std::fs::write(dir.path().join(utf8_name), "utf8 body\n").unwrap();
        std::fs::write(
            dir.path().join("huge.txt"),
            "0123456789abcdef\n".repeat(20_000), // ~340 KiB > 256 KiB cap
        )
        .unwrap();
        // Stage a rename pair (`XY new\0old\0`)
        git_stdout(dir.path(), &["mv", orig_name, renamed_name]).unwrap();

        // Create an untracked symlink pointing outside the repo
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_path, dir.path().join("escape_link")).unwrap();

        let snap = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == spaced && f.status == "untracked"));
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == trailing_space && f.status == "untracked"));
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == utf8_name && f.status == "untracked"));
        let huge_entry = snap
            .files
            .iter()
            .find(|f| f.path == "huge.txt")
            .expect("large untracked file should appear in status");
        assert!(huge_entry
            .diff_preview
            .as_ref()
            .is_some_and(|p| p.len() <= 6000 && p.lines().count() <= 80));
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == renamed_name && f.status == "renamed" && f.staged));
        // Rename source must NOT leak as a bogus parsed status entry
        assert!(!snap.files.iter().any(|f| f.path == orig_name));

        #[cfg(unix)]
        {
            let link_entry = snap
                .files
                .iter()
                .find(|f| f.path == "escape_link")
                .expect("symlink entry should appear in status");
            assert!(
                link_entry.diff_preview.is_none(),
                "untracked symlink must NEVER be read or leaked"
            );
        }

        // Modifying an ALREADY-MODIFIED tracked file (same length!) must change status_fingerprint
        std::fs::write(dir.path().join("tracked.txt"), "v2\n").unwrap();
        let snap_mod1 = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        std::fs::write(dir.path().join("tracked.txt"), "v3\n").unwrap();
        let snap_mod2 = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        assert_ne!(snap_mod1.status_fingerprint, snap_mod2.status_fingerprint);
        assert!(WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "must reject stale",
            &snap_mod1.status_fingerprint
        )
        .is_err());

        // Verify diff works even with repo-controlled `diff.external = false`
        let diff_out = WorkspaceGitEngine::diff(dir.path(), "tracked.txt", false).unwrap();
        assert!(diff_out.contains("+v3"));

        // Git operation marker (e.g. MERGE_HEAD) changes status_fingerprint
        std::fs::write(dir.path().join(".git/MERGE_HEAD"), format!("{}\n", first_oid)).unwrap();
        let snap_merge = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        assert_ne!(snap_mod2.status_fingerprint, snap_merge.status_fingerprint);
        std::fs::remove_file(dir.path().join(".git/MERGE_HEAD")).unwrap();
    }

    #[test]
    fn export_markdown_html_and_jsonl_parity() {
        let sess = Session {
            id: "s_exp".into(),
            title: "Export <Parity>".into(),
            backend: Backend::Gemini,
            ..Default::default()
        };
        let events = vec![
            // Internal / hidden events that must be excluded from ALL exports (including JSONL)
            Event {
                seq: 1,
                id: "e1".into(),
                session_id: "s_exp".into(),
                event_type: "_event_sequence_checkpoint".into(),
                ts: "2026-12-05T00:00:01Z".into(),
                server_internal: true,
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "e2".into(),
                session_id: "s_exp".into(),
                event_type: "user_message".into(),
                ts: "2026-12-05T00:00:02Z".into(),
                prompt: Some("internal wake".into()),
                mailbox_wake_id: Some("wake_42".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                id: "e3".into(),
                session_id: "s_exp".into(),
                event_type: "custom_internal".into(),
                ts: "2026-12-05T00:00:03Z".into(),
                server_internal: true,
                text: Some("secret server note".into()),
                ..Default::default()
            },
            // Real user message
            Event {
                seq: 4,
                id: "e4".into(),
                session_id: "s_exp".into(),
                event_type: "turn_started".into(),
                ts: "2026-12-05T00:00:04Z".into(),
                run_id: Some("r1".into()),
                prompt: Some("Show a rust snippet".into()),
                ..Default::default()
            },
            // Reasoning trace (must NOT become Assistant in HTML!)
            Event {
                seq: 5,
                id: "e5".into(),
                session_id: "s_exp".into(),
                event_type: "reasoning_summary".into(),
                ts: "2026-12-05T00:00:05Z".into(),
                run_id: Some("r1".into()),
                text: Some("Planning <step> 1".into()),
                ..Default::default()
            },
            // Cross-chat event carrying `ev.text` (must NOT become Assistant in HTML!)
            Event {
                seq: 6,
                id: "e6".into(),
                session_id: "s_exp".into(),
                event_type: "cross_chat_handoff".into(),
                ts: "2026-12-05T00:00:06Z".into(),
                target_title: Some("Worker <A>".into()),
                text: Some("Delegated task payload".into()),
                ..Default::default()
            },
            // Arbitrary unknown event carrying `ev.text` (must NOT become Assistant in HTML!)
            Event {
                seq: 7,
                id: "e7".into(),
                session_id: "s_exp".into(),
                event_type: "status_heartbeat".into(),
                ts: "2026-12-05T00:00:07Z".into(),
                text: Some("heartbeat text".into()),
                ..Default::default()
            },
            // Streamed Gemini/Antigravity assistant_text deltas sharing (run_id, item_id)
            Event {
                seq: 8,
                id: "e8".into(),
                session_id: "s_exp".into(),
                event_type: "assistant_text".into(),
                ts: "2026-12-05T00:00:08Z".into(),
                run_id: Some("r1".into()),
                item_id: Some("item_1".into()),
                delta: Some(true),
                text: Some("Hello ".into()),
                ..Default::default()
            },
            Event {
                seq: 9,
                id: "e9".into(),
                session_id: "s_exp".into(),
                event_type: "assistant_text".into(),
                ts: "2026-12-05T00:00:09Z".into(),
                run_id: Some("r1".into()),
                item_id: Some("item_1".into()),
                delta: Some(true),
                text: Some("world!".into()),
                ..Default::default()
            },
            // Tool started & finished containing triple backticks in output
            Event {
                seq: 10,
                id: "e10".into(),
                session_id: "s_exp".into(),
                event_type: "tool_started".into(),
                ts: "2026-12-05T00:00:10Z".into(),
                run_id: Some("r1".into()),
                tool: Some(serde_json::json!({ "name": "Bash", "input": { "cmd": "cat README.md" } })),
                ..Default::default()
            },
            Event {
                seq: 11,
                id: "e11".into(),
                session_id: "s_exp".into(),
                event_type: "tool_finished".into(),
                ts: "2026-12-05T00:00:11Z".into(),
                run_id: Some("r1".into()),
                tool: Some(serde_json::json!({ "name": "Bash" })),
                output: Some("before\n```rust\nfn main() {}\n```\nafter".into()),
                ..Default::default()
            },
            Event {
                seq: 12,
                id: "e12".into(),
                session_id: "s_exp".into(),
                event_type: "tool_failed".into(),
                ts: "2026-12-05T00:00:12Z".into(),
                run_id: Some("r1".into()),
                tool_name: Some("ReadFile".into()),
                message: Some("permission denied".into()),
                ..Default::default()
            },
            Event {
                seq: 13,
                id: "e13".into(),
                session_id: "s_exp".into(),
                event_type: "tool_rejected".into(),
                ts: "2026-12-05T00:00:13Z".into(),
                run_id: Some("r1".into()),
                tool: Some(serde_json::json!({ "name": "WriteFile" })),
                output: Some("````nested````".into()),
                ..Default::default()
            },
            Event {
                seq: 14,
                id: "e14".into(),
                session_id: "s_exp".into(),
                event_type: "tool_result".into(),
                ts: "2026-12-05T00:00:14Z".into(),
                run_id: Some("r1".into()),
                tool_name: Some("LegacyTool".into()),
                output: Some("legacy ok".into()),
                ..Default::default()
            },
        ];

        // Markdown checks
        let md = export_session_markdown(&sess, &events);
        assert_eq!(
            md.matches("## Assistant (").count(),
            1,
            "streamed assistant_text deltas must merge into one Assistant heading: {md}"
        );
        assert!(md.contains("Hello world!"));
        assert!(md.contains("### Tool: `Bash`"));
        assert!(md.contains("### Tool: `ReadFile` (failed)"));
        assert!(md.contains("### Tool: `WriteFile` (rejected)"));
        assert!(md.contains("### Tool: `LegacyTool`"));
        assert!(
            md.contains("````\nbefore\n```rust\nfn main() {}\n```\nafter\n````"),
            "triple backticks inside tool output must use dynamic 4-backtick fence: {md}"
        );
        assert!(
            md.contains("`````\n````nested````\n`````"),
            "4-backtick output must use dynamic 5-backtick fence: {md}"
        );
        assert!(!md.contains("internal wake"));
        assert!(!md.contains("secret server note"));

        // HTML checks
        let html = export_session_html(&sess, &events);
        assert_eq!(
            html.matches("<article class=\"assistant\"><h3>Assistant</h3>").count(),
            1,
            "only real merged assistant_text may render as Assistant: {html}"
        );
        assert!(html.contains("<div>Hello world!</div>"));
        assert!(html.contains("<details class=\"reasoning\"><summary>Reasoning</summary><pre>Planning &lt;step&gt; 1</pre></details>"));
        assert!(html.contains("<article class=\"cross-chat\"><h3>Cross-Chat (Worker &lt;A&gt;)</h3><pre>Delegated task payload</pre></article>"));
        assert!(!html.contains("heartbeat text"));
        assert!(!html.contains("internal wake"));
        assert!(!html.contains("secret server note"));

        // JSONL checks
        let jsonl = export_session_jsonl(&events);
        assert!(!jsonl.contains("_event_sequence_checkpoint"));
        assert!(!jsonl.contains("wake_42"));
        assert!(!jsonl.contains("secret server note"));
        assert!(jsonl.contains("Show a rust snippet"));
        assert_eq!(jsonl.lines().count(), 11);
    }

    #[test]
    fn export_markdown_and_html_include_dm_mail_routes_and_digests_using_preview_body() {
        let sess = Session {
            id: "s_dm_exp".into(),
            title: "DM Export".into(),
            backend: Backend::Codex,
            ..Default::default()
        };
        let mut mail_ev = Event {
            seq: 1,
            id: "e_mail".into(),
            session_id: "s_dm_exp".into(),
            event_type: "chat_conversation_message_received".into(),
            ts: "2026-12-09T03:00:00Z".into(),
            source_session_id: Some("s_peer".into()),
            target_session_id: Some("s_dm_exp".into()),
            source_title: Some("Peer <1>".into()),
            message: Some("Agent mail stored in the chat inbox.".into()),
            ..Default::default()
        };
        mail_ev
            .extra
            .insert("handoff_preview".into(), serde_json::json!("Check build #42"));
        let mut digest_ev = Event {
            seq: 2,
            id: "e_digest".into(),
            session_id: "s_dm_exp".into(),
            event_type: "handoff_digest_received".into(),
            ts: "2026-12-09T03:00:01Z".into(),
            source_title: Some("Upstream".into()),
            ..Default::default()
        };
        digest_ev
            .extra
            .insert("message_body".into(), serde_json::json!("Digest payload body"));
        let route_ev = Event {
            seq: 3,
            id: "e_route".into(),
            session_id: "s_dm_exp".into(),
            event_type: "agent_handoff_route_created".into(),
            ts: "2026-12-09T03:00:02Z".into(),
            target_title: Some("Worker".into()),
            message: Some("Granted cross-chat route to Worker".into()),
            ..Default::default()
        };
        let hidden_wake = Event {
            seq: 4,
            id: "e_wake".into(),
            session_id: "s_dm_exp".into(),
            event_type: "turn_started".into(),
            ts: "2026-12-09T03:00:03Z".into(),
            purpose: Some("chat_mailbox_wake".into()),
            prompt: Some("Hidden wake text".into()),
            ..Default::default()
        };

        let events = vec![mail_ev, digest_ev, route_ev, hidden_wake];
        let md = export_session_markdown(&sess, &events);
        assert!(md.contains("## Cross-Chat (Peer <1>, 2026-12-09T03:00:00Z)\n\nCheck build #42"));
        assert!(!md.contains("Agent mail stored in the chat inbox."));
        assert!(md.contains("## Cross-Chat (Upstream, 2026-12-09T03:00:01Z)\n\nDigest payload body"));
        assert!(md.contains("**Route (2026-12-09T03:00:02Z):** Granted cross-chat route to Worker"));
        assert!(!md.contains("Hidden wake text"));

        let html = export_session_html(&sess, &events);
        assert!(html.contains("<article class=\"cross-chat\"><h3>Cross-Chat (Peer &lt;1&gt;)</h3><pre>Check build #42</pre></article>"));
        assert!(html.contains("<article class=\"cross-chat\"><h3>Cross-Chat (Upstream)</h3><pre>Digest payload body</pre></article>"));
        assert!(html.contains("<article class=\"cross-chat\"><h3>Agent Route</h3><pre>Granted cross-chat route to Worker</pre></article>"));
        assert!(!html.contains("Agent mail stored in the chat inbox."));
        assert!(!html.contains("Hidden wake text"));
    }
}
