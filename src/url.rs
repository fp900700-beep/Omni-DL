//! Lightweight URL parser, percent-decoding, and relative URL resolver.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub query: Option<String>,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let (scheme_raw, rest) = trimmed
            .split_once("://")
            .ok_or_else(|| format!("URL 缺少协议头: {}", trimmed))?;
        let scheme = scheme_raw.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            "ftp" => 21,
            "ftps" => 990,
            "sftp" => 22,
            _ => 0,
        };

        // Strip fragment
        let rest = rest.split('#').next().unwrap_or(rest);

        // Split authority vs path+query
        let (authority, path_and_query) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => match rest.find('?') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, "/"),
            },
        };

        // Extract optional userinfo
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((ui, hp)) => (Some(ui), hp),
            None => (None, authority),
        };
        let (username, password) = match userinfo {
            Some(ui) => match ui.split_once(':') {
                Some((u, p)) => (Some(percent_decode(u)), Some(percent_decode(p))),
                None => (Some(percent_decode(ui)), None),
            },
            None => (None, None),
        };

        // Parse host and optional port (IPv6 bracket aware)
        let (host, port) = if host_port.starts_with('[') {
            let end = host_port
                .find(']')
                .ok_or_else(|| "IPv6 地址缺少右括号".to_string())?;
            let h = host_port[1..end].to_string();
            let after = &host_port[end + 1..];
            let p = if let Some(ps) = after.strip_prefix(':') {
                ps.parse::<u16>().map_err(|_| format!("无效端口: {}", ps))?
            } else {
                default_port
            };
            (h, p)
        } else if let Some((h, ps)) = host_port.rsplit_once(':') {
            let p = ps.parse::<u16>().map_err(|_| format!("无效端口: {}", ps))?;
            (h.to_string(), p)
        } else {
            (host_port.to_string(), default_port)
        };

        if host.is_empty() {
            return Err("URL 主机名为空".to_string());
        }

        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (
                if p.is_empty() {
                    "/".to_string()
                } else {
                    p.to_string()
                },
                Some(q.to_string()),
            ),
            None => (
                if path_and_query.is_empty() {
                    "/".to_string()
                } else {
                    path_and_query.to_string()
                },
                None,
            ),
        };

        Ok(Self {
            scheme,
            username,
            password,
            host,
            port,
            path,
            query,
        })
    }

    pub fn host_header(&self) -> String {
        let is_default = matches!(
            (self.scheme.as_str(), self.port),
            ("http", 80) | ("https", 443) | ("ftp", 21) | ("ftps", 990) | ("sftp", 22)
        );
        let formatted_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if is_default || self.port == 0 {
            formatted_host
        } else {
            format!("{}:{}", formatted_host, self.port)
        }
    }

    pub fn request_target(&self) -> String {
        match &self.query {
            Some(q) => format!("{}?{}", self.path, q),
            None => self.path.clone(),
        }
    }

    pub fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.host_header())
    }

    pub fn resolve(&self, reference: &str) -> Result<String, String> {
        let r = reference.trim();
        if r.contains("://") {
            return Ok(r.to_string());
        }
        if r.starts_with("//") {
            return Ok(format!("{}:{}", self.scheme, r));
        }
        if r.starts_with('/') {
            return Ok(format!("{}{}", self.origin(), r));
        }
        let base_dir = match self.path.rfind('/') {
            Some(idx) => &self.path[..=idx],
            None => "/",
        };
        Ok(format!("{}{}{}", self.origin(), base_dir, r))
    }

    pub fn file_name(&self) -> Option<String> {
        let decoded = percent_decode(self.path.rsplit('/').next()?);
        if decoded.is_empty() || decoded == "/" {
            None
        } else {
            Some(sanitize_filename(&decoded))
        }
    }
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode_bytes(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Prevents path traversal and strips characters forbidden on Windows/Linux filesystems.
pub fn sanitize_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("download.bin")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}
