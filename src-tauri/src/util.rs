//! Small shared helpers.

/// "3.0 MB/s"-style speed for status text.
pub fn format_speed(bytes_per_sec: u64) -> String {
    const UNITS: [&str; 4] = ["B/s", "KB/s", "MB/s", "GB/s"];
    let mut value = bytes_per_sec as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes_per_sec} B/s")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// "3.0 MB"-style size for status text.
pub fn format_bytes(bytes: u64) -> String {
    format_speed(bytes).trim_end_matches("/s").to_string()
}

/// Where Nexdrop keeps its database and small state files.
/// Where the log file lives (Settings > About > Log file).
pub fn log_dir() -> std::path::PathBuf {
    data_dir().join("logs")
}

/// `text` with every web address cut down to its site, for the log file: addresses can
/// contain private tokens. Names our messages quote (“…”) are left out too.
pub fn without_links(text: &str) -> String {
    let mut unquoted = String::with_capacity(text.len());
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '“' => {
                quoted = true;
                unquoted.push_str("“…”");
            }
            '”' => quoted = false,
            c if !quoted => unquoted.push(c),
            _ => {}
        }
    }
    let text = unquoted.as_str();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let after = &rest[at + 3..];
        let end = after.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>' | '<')).unwrap_or(after.len());
        let site = after[..end].split(['/', '?', '#']).next().unwrap_or("");
        // "user:password@site"
        let site = site.rsplit('@').next().unwrap_or("");
        out.push_str(&rest[..at + 3]);
        out.push_str(site);
        if after[..end].len() > site.len() {
            out.push_str("/…");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

pub fn data_dir() -> std::path::PathBuf {
    dirs::data_local_dir()
        .map(|p| p.join("Nexdrop"))
        .unwrap_or_else(|| std::path::PathBuf::from("./nexdrop_data"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_never_contains_a_full_address() {
        assert_eq!(
            without_links("error sending request for url (https://me:pw@cdn.example.com/f/a.zip?token=secret): timed out"),
            "error sending request for url (https://cdn.example.com/…): timed out"
        );
        assert_eq!(without_links("https://a.test?k=1 and http://b.test/x"), "https://a.test/… and http://b.test/…");
        assert_eq!(without_links("no links: 50% done"), "no links: 50% done");
        assert_eq!(without_links("an unsafe file path: “../My diary.txt” (refused)"), "an unsafe file path: “…” (refused)");
    }

    #[test]
    fn formats_speeds() {
        assert_eq!(format_speed(0), "0 B/s");
        assert_eq!(format_speed(900), "900 B/s");
        assert_eq!(format_speed(1536), "1.5 KB/s");
        assert_eq!(format_speed(5 * 1024 * 1024), "5.0 MB/s");
    }
}
