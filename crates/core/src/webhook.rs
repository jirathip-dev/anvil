use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

#[must_use]
pub(crate) fn hmac_sha256_hex(secret: &[u8], msg: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    let hashed;
    let src: &[u8] = if secret.len() > BLOCK {
        hashed = Sha256::digest(secret);
        &hashed
    } else {
        secret
    };
    for (dst, &b) in key.iter_mut().zip(src) {
        *dst = b;
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for ((ip, op), k) in ipad.iter_mut().zip(opad.iter_mut()).zip(key) {
        *ip ^= k;
        *op ^= k;
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    let outer = Sha256::new().chain_update(opad).chain_update(inner).finalize();
    hex_encode(&outer)
}

#[must_use]
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn validate_webhook_url(url: &str) -> Result<()> {
    ensure!(
        !url.chars().any(|c| c.is_whitespace() || c.is_control()),
        "invalid webhook url: it contains whitespace or control characters"
    );
    let rest = url
        .split_once("://")
        .filter(|(scheme, _)| ["http", "https"].iter().any(|s| scheme.eq_ignore_ascii_case(s)))
        .map(|(_, rest)| rest)
        .context("invalid webhook url: it must start with `http://` or `https://`")?;
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    ensure!(
        !host.is_empty() && !host.starts_with(':'),
        "invalid webhook url: the host is missing"
    );
    Ok(())
}

fn curl_command(url: &str, event: &str, sig: Option<&str>) -> Result<Command> {
    validate_webhook_url(url)?;
    let mut c = Command::new("curl");
    c.args(["-sS", "--max-time", "8", "-X", "POST"])
        .args(["-H", "Content-Type: application/json"])
        .args(["-H", &format!("X-Anvil-Event: {event}")]);
    if let Some(sig) = sig {
        c.args(["-H", &format!("X-Anvil-Signature-256: {sig}")]);
    }
    c.args(["--proto", "=http,https", "--proto-redir", "=http,https"])
        .args(["--data-binary", "@-", "--", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(c)
}

pub(crate) fn deliver_async(url: &str, secret: &str, event: &str, body: String) {
    let sig = (!secret.is_empty()).then(|| format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), body.as_bytes())));
    let Ok(mut c) = curl_command(url, event, sig.as_deref()) else {
        return;
    };
    std::thread::spawn(move || {
        if let Ok(mut child) = c.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                drop(stdin.write_all(body.as_bytes()));
            }
            drop(child.wait());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const REJECTED: [&str; 18] = [
        "",
        "example.com/hook",
        "file:///etc/passwd",
        "gopher://example.com/",
        "ftp://example.com/",
        "-ohttp://example.com/",
        "--config=http://example.com/",
        "http:/example.com",
        "http://",
        "https:///hook",
        "http://?q=1",
        "http://:8080/hook",
        "http://user@/hook",
        " http://example.com/",
        "http://example.com/a b",
        "http://example.com/\n",
        "http://example.com/\u{7f}",
        "http://exam\0ple.com/",
    ];

    #[test]
    fn webhook_url_needs_http_or_https_and_a_host() {
        for url in [
            "http://example.com",
            "https://example.com/hook?x=1#y",
            "HTTPS://Example.com/",
            "http://127.0.0.1:8080/hook",
            "http://[::1]:8080/hook",
            "https://user:pass@example.com/hook",
        ] {
            assert!(validate_webhook_url(url).is_ok(), "{url:?} should be accepted");
        }
        for url in REJECTED {
            assert!(validate_webhook_url(url).is_err(), "{url:?} should be rejected");
            assert!(curl_command(url, "push", None).is_err(), "{url:?} must not reach curl");
        }
    }

    #[test]
    fn bug_66_curl_gets_only_http_protocols_and_the_url_after_the_options() -> Result<()> {
        let cmd = curl_command("https://example.com/hook", "push", Some("sha256=ab"))?;
        let args: Vec<_> = cmd.get_args().filter_map(|a| a.to_str()).collect();
        let tail = "--proto =http,https --proto-redir =http,https --data-binary @- -- https://example.com/hook";
        assert!(args.join(" ").ends_with(tail), "{args:?}");
        assert!(args.contains(&"X-Anvil-Signature-256: sha256=ab"), "{args:?}");
        Ok(())
    }
}
