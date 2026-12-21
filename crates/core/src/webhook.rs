use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

/// Standard RFC 2104 HMAC-SHA256 hex digest using sha2 with zero extra dependencies.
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

/// Fire-and-forget signed JSON webhook delivery in a detached thread.
pub(crate) fn deliver_async(url: String, secret: &str, event: String, body: String) {
    let sig = (!secret.is_empty()).then(|| format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), body.as_bytes())));
    std::thread::spawn(move || {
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
        if let Some(sig) = sig {
            c.args(["-H", &format!("X-Anvil-Signature-256: {sig}")]);
        }
        c.args(["--data-binary", "@-", &url])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = c.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                drop(stdin.write_all(body.as_bytes()));
            }
            drop(child.wait());
        }
    });
}
