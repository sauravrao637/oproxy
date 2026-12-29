//! Reads `curl` commands, as people paste them from a terminal, from
//! documentation or from the developer tools of a browser.

use base64::Engine as _;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::middleware::HeaderMap;

/// The request that a `curl` command would send.
#[derive(Debug, Default, serde::Serialize)]
pub struct CurlRequest {
    pub method: String,
    pub url: String,
    pub headers: HeaderMap,
    pub body: String,
}

/// Reads a command. Options that do not change the request are skipped, and
/// those that need a file from the disk of the user are refused.
pub fn parse(command: &str) -> Result<CurlRequest, String> {
    let mut words = shell_words(command)?.into_iter();
    let program = words.next().ok_or("No curl command found")?;
    let program = program.rsplit(['/', '\\']).next().unwrap_or_default();
    if !matches!(program, "curl" | "curl.exe") {
        return Err("Input must start with curl".to_string());
    }

    let mut arguments = Arguments::default();
    while let Some(word) = words.next() {
        if let Some(name) = word.strip_prefix("--") {
            arguments.apply(name, &mut words)?;
        } else if let Some(cluster) = word.strip_prefix('-') {
            arguments.apply_cluster(cluster, &mut words)?;
        } else {
            arguments.set_url(word);
        }
    }
    arguments.into_request()
}

/// What the options read so far ask for.
#[derive(Default)]
struct Arguments {
    method: Option<String>,
    url: Option<String>,
    /// Headers given with `-H`.
    headers: HeaderMap,
    /// Headers that other options stand for, unless `-H` gives them too.
    implied: HeaderMap,
    /// `None` until there is a data option, as an empty body is one too.
    data: Option<String>,
    data_in_query: bool,
    head: bool,
}

impl Arguments {
    /// Applies `-sSLd value` and the like: flags, then perhaps an option whose
    /// value is the rest of the word or the next one.
    fn apply_cluster(
        &mut self,
        cluster: &str,
        words: &mut impl Iterator<Item = String>,
    ) -> Result<(), String> {
        for (at, letter) in cluster.char_indices() {
            let name = long_name(letter);
            if !takes_value(name) {
                self.apply(name, words)?;
                continue;
            }
            let rest = &cluster[at + letter.len_utf8()..];
            return match rest {
                "" => self.apply(name, words),
                value => self.apply(name, &mut std::iter::once(value.to_string())),
            };
        }
        Ok(())
    }

    fn apply(
        &mut self,
        name: &str,
        words: &mut impl Iterator<Item = String>,
    ) -> Result<(), String> {
        if !takes_value(name) {
            match name {
                "get" => self.data_in_query = true,
                "head" => self.head = true,
                _ => {}
            }
            return Ok(());
        }
        let value = words
            .next()
            .ok_or_else(|| format!("The option --{name} has no value"))?;
        match name {
            "url" => self.set_url(value),
            "request" => self.method = Some(value),
            "header" => {
                if let Some((name, value)) = value.split_once(':') {
                    self.headers.append(name.trim(), value.trim());
                } else if let Some(name) = value.strip_suffix(';') {
                    self.headers.append(name.trim(), "");
                }
            }
            "user" => {
                let credentials = base64::engine::general_purpose::STANDARD.encode(value);
                self.imply("authorization", format!("Basic {credentials}"));
            }
            "oauth2-bearer" => self.imply("authorization", format!("Bearer {value}")),
            "user-agent" => self.imply("user-agent", value),
            "referer" => self.imply("referer", value),
            "range" => self.imply("range", format!("bytes={value}")),
            "cookie" if value.contains('=') => self.implied.append("cookie", value),
            "cookie" => return Err(needs_file(name, &value)),
            "data" | "data-ascii" | "data-binary" => match value.strip_prefix('@') {
                Some(file) => return Err(needs_file(name, file)),
                None => self.add_data(&value, "&"),
            },
            "data-raw" => self.add_data(&value, "&"),
            "data-urlencode" => self.add_data(&urlencoded(&value)?, "&"),
            "json" => {
                if let Some(file) = value.strip_prefix('@') {
                    return Err(needs_file(name, file));
                }
                self.add_data(&value, "");
                self.imply("content-type", "application/json");
                self.imply("accept", "application/json");
            }
            "form" | "form-string" => {
                return Err("Form uploads (-F) cannot be imported".to_string());
            }
            "config" | "upload-file" => return Err(needs_file(name, &value)),
            _ => {}
        }
        Ok(())
    }

    fn set_url(&mut self, url: String) {
        self.url.get_or_insert(url);
    }

    fn imply(&mut self, name: &str, value: impl Into<String>) {
        self.implied.insert(name, value);
    }

    fn add_data(&mut self, data: &str, separator: &str) {
        match &mut self.data {
            Some(body) => {
                body.push_str(separator);
                body.push_str(data);
            }
            None => self.data = Some(data.to_string()),
        }
    }

    fn into_request(mut self) -> Result<CurlRequest, String> {
        let url = self.url.take().ok_or("No URL found in curl command")?;
        let mut url = if url.contains("://") {
            url
        } else {
            format!("http://{url}")
        };
        if self.data_in_query
            && let Some(query) = self.data.take()
        {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&query);
        }
        let parsed = reqwest::Url::parse(&url).map_err(|error| format!("Invalid URL: {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("Unsupported URL scheme: {}", parsed.scheme()));
        }
        if self.data.is_some() && !self.implied.contains_key("content-type") {
            self.imply("content-type", "application/x-www-form-urlencoded");
        }
        self.implied
            .retain(|name, _| !self.headers.contains_key(name));
        for (name, value) in &self.implied {
            self.headers.append(name, value);
        }
        let usual = match (self.head, &self.data) {
            (true, _) => "HEAD",
            (false, Some(_)) => "POST",
            (false, None) => "GET",
        };
        let method = self.method.unwrap_or_else(|| usual.to_string());
        reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| format!("Invalid HTTP method: {method}"))?;
        Ok(CurlRequest {
            method,
            url,
            headers: self.headers,
            body: self.data.unwrap_or_default(),
        })
    }
}

fn needs_file(option: &str, file: &str) -> String {
    format!("--{option} reads the file {file}, which oproxy cannot see. Paste its content instead")
}

/// The long form of an option, or nothing for a flag that does not matter here.
fn long_name(letter: char) -> &'static str {
    match letter {
        'A' => "user-agent",
        'b' => "cookie",
        'c' => "cookie-jar",
        'C' => "continue-at",
        'd' => "data",
        'D' => "dump-header",
        'e' => "referer",
        'E' => "cert",
        'F' => "form",
        'G' => "get",
        'H' => "header",
        'I' => "head",
        'K' => "config",
        'm' => "max-time",
        'o' => "output",
        'r' => "range",
        'T' => "upload-file",
        'u' => "user",
        'U' => "proxy-user",
        'w' => "write-out",
        'x' => "proxy",
        'X' => "request",
        _ => "",
    }
}

fn takes_value(name: &str) -> bool {
    matches!(
        name,
        "url"
            | "request"
            | "header"
            | "user"
            | "oauth2-bearer"
            | "user-agent"
            | "referer"
            | "range"
            | "cookie"
            | "data"
            | "data-ascii"
            | "data-binary"
            | "data-raw"
            | "data-urlencode"
            | "json"
            | "form"
            | "form-string"
            | "upload-file"
            | "config"
            // The rest does not change the request, but its value is no URL.
            | "cacert"
            | "capath"
            | "cert"
            | "cert-type"
            | "ciphers"
            | "connect-timeout"
            | "connect-to"
            | "continue-at"
            | "cookie-jar"
            | "dump-header"
            | "interface"
            | "key"
            | "key-type"
            | "limit-rate"
            | "max-redirs"
            | "max-time"
            | "noproxy"
            | "output"
            | "output-dir"
            | "pass"
            | "proxy"
            | "proxy-header"
            | "proxy-user"
            | "resolve"
            | "retry"
            | "retry-delay"
            | "retry-max-time"
            | "socks5"
            | "socks5-hostname"
            | "stderr"
            | "tls-max"
            | "trace"
            | "trace-ascii"
            | "unix-socket"
            | "write-out"
    )
}

/// The value of `--data-urlencode`: `content`, `=content` or `name=content`.
fn urlencoded(value: &str) -> Result<String, String> {
    const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let encode = |text| utf8_percent_encode(text, UNRESERVED).to_string();
    match value.split_once(['=', '@']) {
        None => Ok(encode(value)),
        Some((name, _)) if value[name.len()..].starts_with('@') => {
            Err(needs_file("data-urlencode", &value[name.len() + 1..]))
        }
        Some(("", content)) => Ok(encode(content)),
        Some((name, content)) => Ok(format!("{name}={}", encode(content))),
    }
}

/// Splits a command the way a POSIX shell does, without expanding variables.
/// Commands for the Windows prompt, where `^` escapes, are understood as well.
fn shell_words(command: &str) -> Result<Vec<String>, String> {
    let command = match command.contains("^\"") {
        true => without_carets(command),
        false => command.to_string(),
    };
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_default();
                until('\'', &mut chars, |c, _| word.push(c))?;
            }
            '"' => {
                let word = word.get_or_insert_default();
                until('"', &mut chars, |c, chars| match c {
                    '\\' if skip_line_break(chars) => {}
                    '\\' => match chars.next_if(|next| "\"\\$`".contains(*next)) {
                        Some(escaped) => word.push(escaped),
                        None => word.push('\\'),
                    },
                    c => word.push(c),
                })?;
            }
            '$' if chars.next_if_eq(&'\'').is_some() => {
                let word = word.get_or_insert_default();
                until('\'', &mut chars, |c, chars| match c {
                    '\\' => word.extend(ansi_escape(chars)),
                    c => word.push(c),
                })?;
            }
            '\\' if skip_line_break(&mut chars) => {}
            '\\' => {
                if let Some(escaped) = chars.next() {
                    word.get_or_insert_default().push(escaped);
                }
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Ok(words)
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Skips a line break of any system, if one comes next.
fn skip_line_break(chars: &mut Chars) -> bool {
    let mut ahead = chars.clone();
    ahead.next_if_eq(&'\r');
    let found = ahead.next_if_eq(&'\n').is_some();
    if found {
        *chars = ahead;
    }
    found
}

/// Hands on the characters before the closing `quote`.
fn until(
    quote: char,
    chars: &mut Chars,
    mut take: impl FnMut(char, &mut Chars),
) -> Result<(), String> {
    while let Some(c) = chars.next() {
        if c == quote {
            return Ok(());
        }
        take(c, chars);
    }
    Err(format!("The command has a {quote} without its pair"))
}

/// The character after a backslash in `$'…'`.
fn ansi_escape(chars: &mut Chars) -> Option<char> {
    Some(match chars.next()? {
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'x' => char::from_u32(hex(chars, 2))?,
        'u' => match hex(chars, 4) {
            // Browsers write characters beyond these four digits as two halves.
            high @ 0xD800..=0xDBFF if chars.next_if_eq(&'\\').is_some() => {
                chars.next_if_eq(&'u');
                let halves = [high as u16, hex(chars, 4) as u16];
                char::decode_utf16(halves).next()?.ok()?
            }
            code => char::from_u32(code)?,
        },
        other => other,
    })
}

fn hex(chars: &mut Chars, digits: usize) -> u32 {
    let mut value = 0;
    for _ in 0..digits {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else {
            break;
        };
        chars.next();
        value = value * 16 + digit;
    }
    value
}

/// Undoes the escapes of the Windows prompt, where a caret keeps the next
/// character as it is and one at the end of a line joins it to the next.
fn without_carets(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // An escaped line break inside a value is followed by a real one.
            '^' if skip_line_break(&mut chars) => {}
            '^' => out.extend(chars.next()),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(request: &'a CurlRequest, name: &str) -> Option<&'a str> {
        request.headers.get(name).map(String::as_str)
    }

    #[test]
    fn reads_method_url_headers_and_body() {
        let request = parse(
            "curl -X PUT \\\n  https://api.test/items \\\r\n  -H 'X-Key: a b' -H 'x-key: c' -H 'x-empty;' --data-raw '{\"a\":1}'",
        )
        .unwrap();
        assert_eq!(request.method, "PUT");
        assert_eq!(request.url, "https://api.test/items");
        let keys: Vec<_> = request.headers.get_all("x-key").collect();
        assert_eq!(keys, ["a b", "c"]);
        assert_eq!(header(&request, "x-empty"), Some(""));
        assert_eq!(request.body, r#"{"a":1}"#);
    }

    #[test]
    fn the_method_follows_from_the_other_options() {
        let method = |command| parse(command).unwrap().method;
        assert_eq!(method("curl https://a.test/"), "GET");
        assert_eq!(method("curl -I https://a.test/"), "HEAD");
        assert_eq!(method("curl https://a.test/ -d ''"), "POST");
        assert_eq!(method("curl -d a -XPATCH https://a.test/"), "PATCH");
    }

    #[test]
    fn data_is_joined_and_labelled_as_curl_does() {
        let form = parse("curl a.test -d a=1 --data b=2 --data-urlencode 'c=x &ü'").unwrap();
        assert_eq!(form.url, "http://a.test");
        assert_eq!(form.body, "a=1&b=2&c=x%20%26%C3%BC");
        assert_eq!(
            header(&form, "content-type"),
            Some("application/x-www-form-urlencoded")
        );
        let json = parse("curl a.test --json '{}' -H 'Content-Type: text/plain'").unwrap();
        assert_eq!(header(&json, "accept"), Some("application/json"));
        let query = parse("curl -G 'http://a.test/?q=1' -d a=1").unwrap();
        assert_eq!(
            (query.method.as_str(), query.url.as_str()),
            ("GET", "http://a.test/?q=1&a=1")
        );
        assert_eq!(query.body, "");
    }

    #[test]
    fn credentials_and_cookies_become_headers() {
        let request =
            parse("curl -sSLu user:pw -b 'a=1; b=2' -A me -e http://b.test/ a.test").unwrap();
        assert_eq!(
            header(&request, "authorization"),
            Some("Basic dXNlcjpwdw==")
        );
        assert_eq!(header(&request, "cookie"), Some("a=1; b=2"));
        assert_eq!(header(&request, "user-agent"), Some("me"));
        assert_eq!(header(&request, "referer"), Some("http://b.test/"));
        assert_eq!(request.url, "http://a.test");
    }

    #[test]
    fn values_of_other_options_are_not_the_url() {
        let request =
            parse("curl -o out.json --max-time 5 -x proxy:80 -k --compressed a.test").unwrap();
        assert_eq!(request.url, "http://a.test");
    }

    #[test]
    fn commands_copied_from_browsers_keep_every_character() {
        let bash = parse(r"curl 'http://a.test/' --data-raw $'it\'s \u00fc \ud83d\ude00\n!'");
        assert_eq!(bash.unwrap().body, "it's ü 😀\n!");
        let cmd = parse(
            "curl ^\"http://a.test/?a=1^&b=2^\" ^\r\n  -H ^\"accept: */*^\" ^\r\n  --data-raw ^\"^{^\\^\"a^\\^\":1^}^\"",
        )
        .unwrap();
        assert_eq!(cmd.url, "http://a.test/?a=1&b=2");
        assert_eq!(header(&cmd, "accept"), Some("*/*"));
        assert_eq!(cmd.body, r#"{"a":1}"#);
    }

    #[test]
    fn quotes_work_as_in_a_shell() {
        let words = shell_words(r#"'it'\''s' "a \"b\" \n" c\ d """#).unwrap();
        assert_eq!(words, ["it's", r#"a "b" \n"#, "c d", ""]);
        assert!(shell_words("curl 'http://a.test").is_err());
    }

    #[test]
    fn says_what_it_cannot_import() {
        for (command, reason) in [
            ("not curl", "start with curl"),
            ("", "No curl command"),
            ("curl -X GET -H 'a: b'", "No URL"),
            ("curl file:///tmp/data", "Unsupported URL scheme"),
            ("curl -X 'BAD METHOD' a.test", "Invalid HTTP method"),
            ("curl a.test -d @body.json", "reads the file body.json"),
            (
                "curl a.test --data-urlencode a@b.txt",
                "reads the file b.txt",
            ),
            ("curl a.test -b jar.txt", "reads the file jar.txt"),
            ("curl a.test -F a=b", "Form uploads"),
            ("curl a.test -H", "has no value"),
        ] {
            let error = parse(command).unwrap_err();
            assert!(error.contains(reason), "{command}: {error}");
        }
    }

    #[test]
    fn explicit_headers_replace_what_options_stand_for() {
        for command in [
            "curl a.test -u me:pw -H 'Authorization: Bearer x' -b a=1 -H 'Cookie: b=2'",
            "curl a.test -H 'Authorization: Bearer x' -H 'Cookie: b=2' -b a=1 -u me:pw",
        ] {
            let request = parse(command).unwrap();
            let all = |name| request.headers.get_all(name).collect::<Vec<_>>();
            assert_eq!(all("authorization"), ["Bearer x"], "{command}");
            assert_eq!(all("cookie"), ["b=2"], "{command}");
        }
    }

    #[test]
    fn config_files_are_not_left_out_silently() {
        for command in ["curl a.test -K my.conf", "curl --config my.conf a.test"] {
            assert!(parse(command).unwrap_err().contains("my.conf"));
        }
    }

    #[test]
    fn line_breaks_inside_quotes_stay() {
        let request = parse("curl a.test \\\r\n --data-raw 'a\r\nb' -H \"X: 1\\\r\n2\"").unwrap();
        assert_eq!(request.body, "a\r\nb");
        assert_eq!(header(&request, "x"), Some("12"));
    }
}
