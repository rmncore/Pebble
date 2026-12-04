//! Turns whatever was typed in the address field into a URL.

use url::Url;

pub fn resolve(input: &str, engine: &str) -> String {
    let text = input.trim();
    let lower = text.to_ascii_lowercase();
    if ["http://", "https://", "file://", "about:", "edge://"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
    {
        return text.to_string();
    }
    // Site shortcuts: "yt lofi" searches YouTube.
    if let Some((word, rest)) = text.split_once(' ') {
        let site = match word {
            "yt" => Some(("https://www.youtube.com/results", "search_query")),
            "gh" => Some(("https://github.com/search", "q")),
            "wiki" => Some(("https://en.wikipedia.org/w/index.php", "search")),
            "maps" => Some(("https://www.google.com/maps/search/", "q")),
            _ => None,
        };
        if let Some((base, key)) = site {
            return Url::parse_with_params(base, [(key, rest.trim())]).map(String::from).unwrap_or_default();
        }
    }
    if !text.contains(char::is_whitespace) {
        let authority = text.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.split(':').next().unwrap_or("");
        if host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok() {
            return format!("http://{text}");
        }
        let looks_like_domain = host.contains('.')
            && !host.starts_with('.')
            && !host.ends_with('.')
            && !authority.contains('@');
        if looks_like_domain {
            return format!("https://{text}");
        }
    }
    let base = match engine {
        "duckduckgo" => "https://duckduckgo.com/",
        "bing" => "https://www.bing.com/search",
        "brave" => "https://search.brave.com/search",
        _ => "https://www.google.com/search",
    };
    Url::parse_with_params(base, [("q", text)])
        .map(String::from)
        .unwrap_or_default()
}

pub fn host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_searches() {
        assert_eq!(resolve("yt lo fi", ""), "https://www.youtube.com/results?search_query=lo+fi");
        assert_eq!(resolve("example.com/a", ""), "https://example.com/a");
        assert_eq!(resolve("localhost:3000", ""), "http://localhost:3000");
        assert_eq!(resolve("https://a.test", ""), "https://a.test");
        assert_eq!(resolve("rust lang", ""), "https://www.google.com/search?q=rust+lang");
        assert!(resolve("javascript:alert(1)", "google").starts_with("https://www.google.com/"));
        assert!(resolve("user@mail.com", "").starts_with("https://www.google.com/"));
    }
}
