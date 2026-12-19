use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

/// Standard RFC 2104 HMAC-SHA256 hex digest using sha2 with zero extra dependencies.
#[must_use]
pub fn hmac_sha256_hex(secret: &[u8], msg: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    if secret.len() > BLOCK {
        let hashed = Sha256::digest(secret);
        for (dst, src) in key.iter_mut().zip(hashed.iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in key.iter_mut().zip(secret.iter()) {
            *dst = *src;
        }
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for ((ip, op), k) in ipad.iter_mut().zip(opad.iter_mut()).zip(key.iter()) {
        *ip ^= *k;
        *op ^= *k;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex_encode(&outer.finalize())
}

#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        if write!(&mut out, "{b:02x}").is_err() {
            break;
        }
    }
    out
}

/// Fire-and-forget signed JSON webhook delivery in a detached thread.
pub fn deliver_async(url: String, secret: &str, event: String, body: String) {
    let sig = if secret.is_empty() {
        String::new()
    } else {
        format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), body.as_bytes()))
    };
    std::thread::spawn(move || {
        let mut cmd = Command::new("curl");
        cmd.args([
            "-sS",
            "--max-time",
            "8",
            "-X",
            "POST",
            "-K",
            "-",
            "--data-binary",
            "@-",
            &url,
        ]);
        // Pass headers on curl -K? Simpler: pass --data-binary via arg? Wait: body can be passed via stdin
        // and non-secret headers via -H; signature is derived per-payload (never the raw secret).
        drop(cmd);
        let mut c = Command::new("curl");
        c.args([
            "-sS",
            "--max-time",
            "8",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-H",
            &format!("X-Anvil-Event: {event}"),
        ]);
        if !sig.is_empty() {
            c.args(["-H", &format!("X-Anvil-Signature-256: {sig}")]);
        }
        c.args(["--data-binary", "@-", &url]);
        c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(mut child) = c.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                drop(stdin.write_all(body.as_bytes()));
            }
            drop(child.wait());
        }
    });
}
