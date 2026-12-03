//! Sizes as people type them and read them.

/// Parses `12.7T`, `14TB`, `500G`, `4TiB` or a plain byte count.
/// `T`/`TiB` are binary (as `lsblk` prints), `TB` is decimal (as on the
/// drive's label).
pub fn parse(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("not a size: {s}"))?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kib" => 1024.0,
        "m" | "mib" => 1024f64.powi(2),
        "g" | "gib" => 1024f64.powi(3),
        "t" | "tib" => 1024f64.powi(4),
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        _ => return Err(format!("unknown unit in {s}")),
    };
    Ok((n * mult) as u64)
}

/// Binary units, two decimals: `12.70 TiB`.
pub fn show(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", UNITS[u])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binary_and_decimal() {
        assert_eq!(parse("1G").unwrap(), 1 << 30);
        assert_eq!(parse("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse("14TB").unwrap(), 14_000_000_000_000);
        assert_eq!(parse("4096").unwrap(), 4096);
        assert!(parse("12X").is_err());
        assert!(parse("big").is_err());
    }
}
