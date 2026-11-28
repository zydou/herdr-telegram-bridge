//! JSONL logging to stderr.
//!
//! Every log line is one JSON object: {"ts", "msg"} plus whatever context the
//! caller passes (content, pane, agent, source). There are no levels and no
//! rotation: the volume is a few hundred lines a day, and `htb ensure` decides
//! where the daemon's stderr lands — append into <state>/log.jsonl (truncating
//! it first when it has grown past 10MB) while a foreground `htb daemon`
//! simply shows the same lines on the terminal. Timestamps are UTC
//! (RFC 3339, millisecond precision); the conversion is hand-rolled so no
//! time crate rides along for logging alone.

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

/// Append one JSONL line to stderr, flushing immediately — the daemon may be
/// killed by a signal at any moment, so no line may sit in a buffer.
pub fn log(msg: &str, kv: &[(&str, &str)]) {
    let mut obj = serde_json::Map::new();
    obj.insert("ts".into(), serde_json::Value::String(now_rfc3339_millis()));
    obj.insert("msg".into(), serde_json::Value::String(msg.to_string()));
    for (k, v) in kv {
        obj.insert((*k).into(), serde_json::Value::String((*v).to_string()));
    }
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{}", serde_json::Value::Object(obj));
    let _ = err.flush();
}

pub fn now_rfc3339_millis() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (y, m, day) = civil_from_days(secs.div_euclid(86_400));
    let tod = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60,
        d.subsec_millis()
    )
}

/// Days-since-epoch to (year, month, day) in the proleptic Gregorian calendar.
/// Howard Hinnant's `civil_from_days` — public domain, exact for all dates.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_shape() {
        let ts = now_rfc3339_millis();
        // 2026-11-26T18:07:15.123Z — 24 chars, digits and separators in place
        assert_eq!(ts.len(), 24, "{ts}");
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[10..11], "T");
    }

    #[test]
    fn epoch_zero_formats_to_1970() {
        assert_eq!(format_epoch(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_epoch(1_800 * 86_400 + 3661),
            "1974-12-06T01:01:01.000Z"
        );
    }

    fn format_epoch(secs: i64) -> String {
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let tod = secs.rem_euclid(86_400);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
            tod / 3600,
            (tod % 3600) / 60,
            tod % 60
        )
    }
}
