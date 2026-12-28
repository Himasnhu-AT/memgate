//! Parsing and printing sizes, counts and durations.

use std::time::Duration;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;

/// Parses a memory size. A bare number is in GB (`9`, `2.5`); a suffix picks
/// the unit: `K`, `M`, `G`, `T`, optionally followed by `B` or `iB` (`512M`,
/// `1.5GB`). Units are binary: 1G = 1024 MB.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let lower = s.trim().to_ascii_lowercase();
    let split = lower
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(lower.len());
    let (num, unit) = lower.split_at(split);
    if num.is_empty() {
        return Err(format!("`{s}` is not a size (examples: 9, 2.5, 512M, 12G)"));
    }
    let mult = match unit.trim() {
        "" | "g" | "gb" | "gib" => GIB as f64,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => MIB as f64,
        "t" | "tb" | "tib" => (GIB * 1024) as f64,
        "b" => 1.0,
        _ => return Err(format!("unknown unit in `{s}` (use K, M, G or T)")),
    };
    let n: f64 = num
        .parse()
        .map_err(|_| format!("`{s}` is not a size (examples: 9, 2.5, 512M, 12G)"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("`{s}` is not a size"));
    }
    Ok((n * mult).round() as u64)
}

/// Parses a count of at least 1.
pub fn parse_count(s: &str) -> Result<usize, String> {
    match s.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!("`{s}` is not a whole number of at least 1")),
    }
}

/// Parses a non-negative number of seconds (fractions allowed).
pub fn parse_secs(s: &str) -> Result<f64, String> {
    match s.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => Ok(n),
        _ => Err(format!("`{s}` is not a number of seconds")),
    }
}

/// `3.42 GB` from 1 GB up, `512 MB` below.
pub fn fmt_size(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes >= GIB {
        format!("{:.2} GB", b / GIB as f64)
    } else {
        format!("{:.0} MB", b / MIB as f64)
    }
}

/// `6 GB`, `2.5 GB`, `512 MB`: for limits, where two decimals are noise.
pub fn short_size(bytes: u64) -> String {
    if bytes < GIB {
        return fmt_size(bytes);
    }
    let n = format!("{:.1}", bytes as f64 / GIB as f64);
    format!("{} GB", n.strip_suffix(".0").unwrap_or(&n))
}

/// `850ms`, `12.3s`, `2m10s`, `1h02m`.
pub fn fmt_dur(d: Duration) -> String {
    let ms = d.as_millis() as u64;
    let s = ms / 1000;
    if ms < 1000 {
        format!("{ms}ms")
    } else if s < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("9"), Ok(9 * GIB));
        assert_eq!(parse_size("2.5"), Ok(5 * GIB / 2));
        assert_eq!(parse_size("512M"), Ok(512 * MIB));
        assert_eq!(parse_size("512mb"), Ok(512 * MIB));
        assert_eq!(parse_size(" 12 GiB "), Ok(12 * GIB));
        assert_eq!(parse_size("64k"), Ok(64 * 1024));
        assert_eq!(parse_size("1T"), Ok(1024 * GIB));
        assert_eq!(parse_size("0"), Ok(0));
        assert!(parse_size("-1").is_err());
        assert!(parse_size("lots").is_err());
        assert!(parse_size("5X").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn counts_and_secs() {
        assert_eq!(parse_count("3"), Ok(3));
        assert!(parse_count("0").is_err());
        assert!(parse_count("x").is_err());
        assert_eq!(parse_secs("1.5"), Ok(1.5));
        assert!(parse_secs("-2").is_err());
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_size(3 * GIB + GIB / 2), "3.50 GB");
        assert_eq!(fmt_size(300 * MIB), "300 MB");
        assert_eq!(fmt_dur(Duration::from_millis(850)), "850ms");
        assert_eq!(fmt_dur(Duration::from_millis(12_340)), "12.3s");
        assert_eq!(fmt_dur(Duration::from_secs(130)), "2m10s");
        assert_eq!(fmt_dur(Duration::from_secs(3720)), "1h02m");
    }
}
