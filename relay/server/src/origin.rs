//! Web origins, written in one way so that two can be compared.

/// An origin as a browser writes it in `Origin`: `scheme://host[:port]` in lower case, the
/// scheme `https` or `http`, without the scheme's default port. `None` for anything else, such
/// as a path, `*` or `null`.
#[must_use]
pub fn normalize(text: &str) -> Option<String> {
    if !text.is_ascii() {
        return None;
    }
    let text = text.trim().to_ascii_lowercase();
    let (scheme, rest) = text.split_once("://")?;
    let default = match scheme {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let bad = |c: char| matches!(c, '/' | '?' | '#' | '@' | '*' | ' ') || c.is_control();
    if rest.is_empty() || rest.contains(bad) {
        return None;
    }
    // An IPv6 host is in brackets; the port follows the last colon outside them.
    let (host, port) = match rest.rfind(':') {
        Some(at) if !rest[at..].contains(']') => (&rest[..at], Some(&rest[at + 1..])),
        _ => (rest, None),
    };
    if host.is_empty() {
        return None;
    }
    let Some(port) = port else {
        return Some(format!("{scheme}://{host}"));
    };
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // The port as a number: `:0443` is the default port too.
    match port.parse::<u16>().ok()? {
        port if port == default => Some(format!("{scheme}://{host}")),
        port => Some(format!("{scheme}://{host}:{port}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_written_as_browsers_write_them() {
        assert_eq!(
            normalize("HTTPS://App.Example.org:443").as_deref(),
            Some("https://app.example.org")
        );
        assert_eq!(
            normalize("http://localhost:5173").as_deref(),
            Some("http://localhost:5173")
        );
        assert_eq!(
            normalize("http://[::1]:8080").as_deref(),
            Some("http://[::1]:8080")
        );
        assert_eq!(normalize("http://[::1]").as_deref(), Some("http://[::1]"));
        assert_eq!(
            normalize("https://app.example.org:0443").as_deref(),
            Some("https://app.example.org")
        );
        assert_eq!(
            normalize("http://localhost:08080").as_deref(),
            Some("http://localhost:8080")
        );
        for bad in [
            "*",
            "null",
            "app.example.org",
            "https://app.example.org/",
            "https://app.example.org/path",
            "ftp://app.example.org",
            "https://user@app.example.org",
            "https://app.example.org:",
            "https://app.example.org:99999",
            "https://",
            "https://ex\u{e4}mple.org",
        ] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
    }
}
