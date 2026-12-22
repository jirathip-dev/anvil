use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn validate_repo_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 100 {
        bail!("invalid repo name `{name}`");
    }
    if name.starts_with('.') || name.contains("..") {
        bail!("invalid repo name `{name}`");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("repo name `{name}` contains invalid characters");
    }
    Ok(())
}

pub fn bare_path(forge_dir: &Path, repo: &str) -> Result<PathBuf> {
    validate_repo_name(repo)?;
    Ok(forge_dir.join(format!("{repo}.git")))
}

fn run_git(args: &[&str], dir: Option<&Path>) -> Result<String> {
    run_git_env::<&str, &str>(args, dir, &[])
}

fn run_git_env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
    args: &[&str],
    dir: Option<&Path>,
    env: &[(K, V)],
) -> Result<String> {
    let stdout = run_git_bytes_env(args, dir, env)?;
    Ok(String::from_utf8_lossy(&stdout).to_string())
}

pub struct BareRepo {
    pub name: String,
    pub path: PathBuf,
    pub default_branch: String,
    pub(crate) default_ref: String,
    pub branches: Vec<String>,
}

/// Matches Git's `SYMREF_MAXDEPTH` (`refs.c`): at most 5 ref lookups (4 symbolic-ref hops).
const MAX_SYMREF_DEPTH: usize = 5;
/// Maximum bytes read from a single loose ref file. Real loose refs are either a 40/64-byte hex
/// OID followed by whitespace or `ref: <refname>\n` (bounded by `PATH_MAX`), so capping reads
/// prevents `RefRule::Full` probes (e.g. a branch named `logs/HEAD`) from loading large unrelated
/// files in the git dir into memory.
const MAX_LOOSE_REF_BYTES: usize = 8192;
const LOOSE_REF_HEAD_LEN: usize = 128;
const LOOSE_REF_HEAD_READ: u64 = 128;
const LOOSE_REF_TAIL_READ: u64 = 8193 - LOOSE_REF_HEAD_READ;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    const fn hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        }
    }

    fn is_valid_oid_bytes(self, bytes: &[u8]) -> bool {
        bytes.len() == self.hex_len() && bytes.iter().all(u8::is_ascii_hexdigit)
    }

    fn is_valid_oid(self, s: &str) -> bool {
        self.is_valid_oid_bytes(s.as_bytes())
    }
}

const fn is_git_space_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn trim_git_space(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if is_git_space_byte(first) {
            bytes = rest;
        } else {
            break;
        }
    }
    trim_git_space_end(bytes)
}

fn trim_git_space_end(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if is_git_space_byte(last) {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Matches Git's `check_refname_component` (`refs.c`) for a single `/`-delimited ref path segment.
fn is_valid_git_ref_component(component: &[u8]) -> bool {
    if component.is_empty() || component.starts_with(b".") || component.ends_with(b".lock") {
        return false;
    }
    let mut prev = 0_u8;
    for &b in component {
        if b == b'/' || b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\') {
            return false;
        }
        if (prev == b'.' && b == b'.') || (prev == b'@' && b == b'{') {
            return false;
        }
        prev = b;
    }
    true
}

fn has_valid_git_ref_chars_and_components(bytes: &[u8]) -> bool {
    !bytes.is_empty() && !bytes.ends_with(b".") && bytes.split(|&b| b == b'/').all(is_valid_git_ref_component)
}

/// Matches Git's `check_refname_format(refname, flags)` (`refs.c`).
///
/// When `allow_onelevel` is `false`, requires at least one `/` (matching `flags = 0`, used for
/// full refnames and symlink symref targets). When `allow_onelevel` is `true`, also accepts
/// single-level refs such as `HEAD` or `ORIG_HEAD` (matching `REFNAME_ALLOW_ONELEVEL`).
pub(crate) fn is_valid_git_refname(refname: &[u8], allow_onelevel: bool) -> bool {
    refname != b"@" && (allow_onelevel || refname.contains(&b'/')) && has_valid_git_ref_chars_and_components(refname)
}

/// Whether `branch` is a valid branch name under `refs/heads/<branch>` according to Git's
/// `check_refname_format("refs/heads/<branch>", 0)`.
fn is_valid_branch_name(branch: &[u8]) -> bool {
    has_valid_git_ref_chars_and_components(branch)
}

/// Matches Git's `files_read_raw_ref` symlink check (`starts_with(target, "refs/")` and
/// `check_refname_format(target, 0) == 0`).
fn is_valid_symlink_ref_target(target: &[u8]) -> bool {
    target.starts_with(b"refs/") && is_valid_git_refname(target, false)
}

#[cfg(unix)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "non-Unix fallback returns None for non-UTF-8 paths"
)]
fn path_to_raw_bytes(path: &Path) -> Option<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_to_raw_bytes(path: &Path) -> Option<&[u8]> {
    path.to_str().map(str::as_bytes)
}

#[cfg(unix)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "non-Unix fallback returns None for non-UTF-8 paths"
)]
fn join_ref_path(bare_dir: &Path, refname: &[u8]) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    Some(bare_dir.join(OsStr::from_bytes(refname)))
}

#[cfg(not(unix))]
fn join_ref_path(bare_dir: &Path, refname: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(refname).ok().map(|s| bare_dir.join(s))
}

enum LooseRef {
    Missing,
    Oid(String),
    Symref(Vec<u8>),
    Invalid,
    Unreadable(std::io::Error),
}

fn classify_loose_ref_err(path: &Path, err: std::io::Error) -> LooseRef {
    match err.kind() {
        std::io::ErrorKind::NotADirectory => LooseRef::Missing,
        std::io::ErrorKind::NotFound => match std::fs::symlink_metadata(path) {
            // A dangling symlink reports NotFound on read() even though the ref path exists on disk.
            Ok(_) => LooseRef::Invalid,
            Err(meta_err)
                if matches!(
                    meta_err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                LooseRef::Missing
            }
            Err(meta_err) => LooseRef::Unreadable(meta_err),
        },
        std::io::ErrorKind::IsADirectory | std::io::ErrorKind::PermissionDenied => {
            // A directory at a ref path (e.g. an empty `refs/heads/release/` namespace dir)
            // is not a loose ref file and must fall back to `packed-refs`, matching Git.
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_dir() => LooseRef::Missing,
                Ok(meta) if meta.file_type().is_symlink() && err.kind() == std::io::ErrorKind::IsADirectory => {
                    LooseRef::Invalid
                }
                Err(meta_err)
                    if matches!(
                        meta_err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    LooseRef::Missing
                }
                _ => LooseRef::Unreadable(err),
            }
        }
        _ => LooseRef::Unreadable(err),
    }
}

/// Inspect `path` via `lstat` before opening it so directories fall back to `packed-refs`,
/// non-regular files (FIFOs, sockets, devices) are rejected without blocking, and Git symlink
/// symbolic refs (`core.preferSymlinkRefs=true`) are interpreted relative to the repository's
/// git dir instead of being followed by the OS.
fn inspect_loose_ref_path(path: &Path) -> Option<LooseRef> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(LooseRef::Missing);
        }
        Err(e) => return Some(LooseRef::Unreadable(e)),
    };
    let ft = meta.file_type();
    if ft.is_dir() {
        return Some(LooseRef::Missing);
    }
    if ft.is_symlink() {
        match std::fs::read_link(path) {
            Ok(link_target) => {
                if let Some(target) = path_to_raw_bytes(&link_target) {
                    if is_valid_symlink_ref_target(target) {
                        return Some(LooseRef::Symref(target.to_vec()));
                    }
                }
                match std::fs::metadata(path) {
                    Ok(target_meta) if !target_meta.is_file() => return Some(LooseRef::Invalid),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        return Some(LooseRef::Invalid);
                    }
                    Err(e) => return Some(LooseRef::Unreadable(e)),
                    Ok(_) => return None,
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Some(LooseRef::Missing);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                // Symlink was replaced by a regular file between lstat and readlink.
                return None;
            }
            Err(e) => return Some(LooseRef::Unreadable(e)),
        }
    }
    if !ft.is_file() {
        return Some(LooseRef::Invalid);
    }
    None
}

fn read_loose_ref_file(path: &Path, object_format: ObjectFormat) -> LooseRef {
    if let Some(early) = inspect_loose_ref_path(path) {
        return early;
    }
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => return classify_loose_ref_err(path, e),
    };
    let mut bytes = Vec::new();
    if let Err(e) = (&file).take(LOOSE_REF_HEAD_READ).read_to_end(&mut bytes) {
        return classify_loose_ref_err(path, e);
    }
    if bytes.starts_with(b"ref:") {
        if bytes.len() == LOOSE_REF_HEAD_LEN {
            if let Err(e) = (&file).take(LOOSE_REF_TAIL_READ).read_to_end(&mut bytes) {
                return classify_loose_ref_err(path, e);
            }
        }
        if bytes.len() > MAX_LOOSE_REF_BYTES {
            return LooseRef::Invalid;
        }
        let Some(rest) = bytes.strip_prefix(b"ref:") else {
            return LooseRef::Invalid;
        };
        // Git trims only ASCII whitespace (`' '`, `\t`, `\n`, `\r`) around symref targets,
        // preserving valid UTF-8 (e.g. `\u{00A0}`) and arbitrary non-UTF-8 byte refnames.
        let target = trim_git_space(rest);
        if target.is_empty() {
            LooseRef::Invalid
        } else {
            LooseRef::Symref(target.to_vec())
        }
    } else {
        // Match Git's `parse_loose_ref_contents`: a valid OID prefix followed by EOF or ASCII
        // whitespace, without reading beyond the initial 128-byte head chunk.
        let hex_len = object_format.hex_len();
        if let Some(head) = bytes.get(..hex_len) {
            if object_format.is_valid_oid_bytes(head) && bytes.get(hex_len).is_none_or(|&b| is_git_space_byte(b)) {
                if let Ok(oid) = std::str::from_utf8(head) {
                    return LooseRef::Oid(oid.to_ascii_lowercase());
                }
            }
        }
        LooseRef::Invalid
    }
}

#[derive(Default)]
struct RepoConfig {
    repository_format_version: Option<String>,
    object_format: Option<String>,
    refstorage: Option<String>,
}

#[derive(Clone, Copy)]
enum ConfigSection {
    Other,
    Core,
    Extensions,
}

/// Parse a Git integer config value (`git_config_int` / `git_parse_signed` in `config.c`):
/// optional leading whitespace, optional `+`/`-` sign, base-0 radix (`0x`/`0X` hex, leading `0`
/// octal, otherwise decimal), and optional `k`/`m`/`g` (case-insensitive) binary unit suffix,
/// fitting in `i32`.
fn parse_git_config_int(raw: &str) -> Result<i32> {
    let s = raw.trim_start();
    if s.is_empty() {
        bail!("empty numeric config value");
    }
    let (negative, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    if rest.is_empty() {
        bail!("invalid numeric config value `{raw}`");
    }
    let (num_str, factor): (&str, i64) = if let Some(prefix) = rest.strip_suffix(['k', 'K']) {
        (prefix, 1024)
    } else if let Some(prefix) = rest.strip_suffix(['m', 'M']) {
        (prefix, 1024 * 1024)
    } else if let Some(prefix) = rest.strip_suffix(['g', 'G']) {
        (prefix, 1024 * 1024 * 1024)
    } else {
        (rest, 1)
    };
    let (digits, radix) = if let Some(hex) = num_str.strip_prefix("0x").or_else(|| num_str.strip_prefix("0X")) {
        (hex, 16)
    } else if num_str.starts_with('0') && num_str.len() > 1 {
        (num_str, 8)
    } else {
        (num_str, 10)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("invalid numeric config value `{raw}`");
    }
    let mag = i64::from_str_radix(digits, radix).with_context(|| format!("invalid numeric config value `{raw}`"))?;
    let scaled = mag
        .checked_mul(factor)
        .ok_or_else(|| anyhow!("numeric config value `{raw}` out of range"))?;
    let signed = if negative {
        scaled
            .checked_neg()
            .ok_or_else(|| anyhow!("numeric config value `{raw}` out of range"))?
    } else {
        scaled
    };
    i32::try_from(signed).with_context(|| format!("numeric config value `{raw}` out of range"))
}

enum EscapeOutcome {
    Continue,
    Invalid,
    Eof,
}

struct ConfigCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ConfigCursor<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos = self.pos.saturating_add(1);
        Some(b)
    }

    fn skip_to_newline(&mut self) {
        while let Some(b) = self.bump() {
            if b == b'\n' {
                break;
            }
        }
    }

    fn skip_all_ws(&mut self) {
        while self.peek().is_some_and(is_git_space_byte) {
            let _ = self.bump();
        }
    }

    fn skip_horiz_ws(&mut self) {
        while self.peek().is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r')) {
            let _ = self.bump();
        }
    }

    /// Consume `[section]` or `[section "subsection"]` (stopping at unquoted `]` or `\n`).
    fn parse_section_header(&mut self) -> ConfigSection {
        let _ = self.bump(); // consume '['
        let start = self.pos;
        let mut name_end = start;
        let mut in_quotes = false;
        let mut escaped = false;
        let mut has_extra = false;

        while let Some(b) = self.bump() {
            if b == b'\n' {
                return ConfigSection::Other;
            }
            if escaped {
                escaped = false;
                continue;
            }
            if in_quotes {
                escaped = b == b'\\';
                in_quotes = b != b'"';
                continue;
            }
            if b == b']' {
                return if has_extra {
                    ConfigSection::Other
                } else {
                    classify_config_section(self.bytes.get(start..name_end).unwrap_or_default())
                };
            }
            if b == b'"' {
                in_quotes = true;
                has_extra = true;
            } else if is_git_space_byte(b) {
                has_extra = true;
            } else if !has_extra {
                name_end = self.pos;
            }
        }
        ConfigSection::Other
    }

    fn consume_value_escape(&mut self, out: &mut Vec<u8>, trim_floor: &mut usize) -> EscapeOutcome {
        let Some(next) = self.bump() else {
            return EscapeOutcome::Eof;
        };
        let decoded = match next {
            b'\n' => return EscapeOutcome::Continue,
            b'\r' if self.peek() == Some(b'\n') => {
                let _ = self.bump();
                return EscapeOutcome::Continue;
            }
            b'n' => b'\n',
            b't' => b'\t',
            b'b' => 0x08,
            b'"' => b'"',
            b'\\' => b'\\',
            _ => return EscapeOutcome::Invalid,
        };
        out.push(decoded);
        *trim_floor = out.len();
        EscapeOutcome::Continue
    }

    /// Consume a Git config value after `=`, handling double-quoted segments, escape sequences,
    /// `\<LF>` / `\<CRLF>` line continuations, unquoted whitespace trimming, and `#`/`;` comments.
    fn parse_value(&mut self) -> Option<String> {
        let mut out = Vec::new();
        let mut in_quotes = false;
        let mut invalid = false;
        let mut trim_floor = 0;

        while let Some(b) = self.bump() {
            match b {
                b'\n' => break,
                b'\r' if self.peek() == Some(b'\n') => {
                    let _ = self.bump();
                    break;
                }
                b'\\' => {
                    // Git flushes pending unquoted whitespace before handling `\` when the value
                    // is already non-empty (so `sha256   \<LF>   ` preserves the spaces before `\`).
                    if !out.is_empty() {
                        trim_floor = out.len();
                    }
                    match self.consume_value_escape(&mut out, &mut trim_floor) {
                        EscapeOutcome::Continue => {}
                        EscapeOutcome::Invalid => invalid = true,
                        EscapeOutcome::Eof => break,
                    }
                }
                b'"' => {
                    in_quotes = !in_quotes;
                    if !out.is_empty() {
                        trim_floor = out.len();
                    }
                }
                b'#' | b';' if !in_quotes => {
                    self.skip_to_newline();
                    break;
                }
                b' ' | b'\t' | b'\r' if !in_quotes => {
                    if !out.is_empty() {
                        out.push(b);
                    }
                }
                other => {
                    out.push(other);
                    trim_floor = out.len();
                }
            }
        }
        if invalid || in_quotes {
            return None;
        }
        out.truncate(trim_floor);
        Some(String::from_utf8_lossy(&out).into_owned())
    }

    fn parse_entry(&mut self, section: ConfigSection, cfg: &mut RepoConfig) {
        let key_start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b'=' | b'#' | b';') || is_git_space_byte(b) {
                break;
            }
            let _ = self.bump();
        }
        let key = self.bytes.get(key_start..self.pos).unwrap_or_default();
        self.skip_horiz_ws();
        match self.peek() {
            Some(b'=') => {
                let _ = self.bump();
                match self.parse_value() {
                    Some(cleaned) => record_config_value(section, key, cleaned, cfg),
                    None => record_bare_config_key(section, key, cfg),
                }
            }
            Some(b'#' | b';') => {
                self.skip_to_newline();
                record_bare_config_key(section, key, cfg);
            }
            Some(b'\n') | None => {
                let _ = self.bump();
                record_bare_config_key(section, key, cfg);
            }
            Some(_) => {
                self.skip_to_newline();
            }
        }
    }
}

fn classify_config_section(name: &[u8]) -> ConfigSection {
    if name.eq_ignore_ascii_case(b"core") {
        ConfigSection::Core
    } else if name.eq_ignore_ascii_case(b"extensions") {
        ConfigSection::Extensions
    } else {
        ConfigSection::Other
    }
}

fn record_config_value(section: ConfigSection, key: &[u8], cleaned: String, cfg: &mut RepoConfig) {
    match section {
        ConfigSection::Core if key.eq_ignore_ascii_case(b"repositoryformatversion") => {
            cfg.repository_format_version = Some(cleaned);
        }
        ConfigSection::Extensions if key.eq_ignore_ascii_case(b"objectformat") => {
            cfg.object_format = Some(cleaned);
        }
        ConfigSection::Extensions if key.eq_ignore_ascii_case(b"refstorage") && !cleaned.is_empty() => {
            cfg.refstorage = Some(cleaned);
        }
        _ => {}
    }
}

fn record_bare_config_key(section: ConfigSection, key: &[u8], cfg: &mut RepoConfig) {
    match section {
        ConfigSection::Core if key.eq_ignore_ascii_case(b"repositoryformatversion") => {
            cfg.repository_format_version = Some(String::new());
        }
        ConfigSection::Extensions if key.eq_ignore_ascii_case(b"objectformat") => {
            cfg.object_format = Some(String::new());
        }
        _ => {}
    }
}

/// Inspect `bare_dir/config` for `[core] repositoryformatversion` and `[extensions]`
/// `objectformat` / `refstorage` (last value wins, matching Git).
fn parse_repo_config_bytes(bytes: &[u8]) -> RepoConfig {
    // Git's config parser skips a single leading UTF-8 BOM before parsing sections.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut cursor = ConfigCursor::new(bytes);
    let mut section = ConfigSection::Other;
    let mut cfg = RepoConfig::default();
    loop {
        cursor.skip_all_ws();
        match cursor.peek() {
            None => break,
            Some(b'#' | b';') => cursor.skip_to_newline(),
            Some(b'[') => section = cursor.parse_section_header(),
            Some(_) => cursor.parse_entry(section, &mut cfg),
        }
    }
    cfg
}

fn read_repo_config(bare_dir: &Path) -> Result<RepoConfig> {
    match std::fs::read(bare_dir.join("config")) {
        Ok(bytes) => Ok(parse_repo_config_bytes(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RepoConfig::default()),
        Err(e) => Err(e).context("reading repository config"),
    }
}

impl RepoConfig {
    fn uses_non_files_refstorage(&self) -> bool {
        self.refstorage
            .as_deref()
            .is_some_and(|v| !v.eq_ignore_ascii_case("files"))
    }

    fn object_format(&self) -> Result<ObjectFormat> {
        let version = match self.repository_format_version.as_deref() {
            None => 0_i32,
            Some(v) => {
                parse_git_config_int(v).with_context(|| format!("invalid core.repositoryformatversion `{v}`"))?
            }
        };
        if version > 1 {
            bail!("unsupported core.repositoryformatversion `{version}`");
        }
        if version < 0 {
            // Git ignores `[extensions]` when core.repositoryformatversion < 0 and defaults to sha1.
            return Ok(ObjectFormat::Sha1);
        }
        match self.object_format.as_deref() {
            None => Ok(ObjectFormat::Sha1),
            Some(fmt) => {
                if version < 1 {
                    bail!("extensions.objectformat `{fmt}` requires core.repositoryformatversion >= 1");
                }
                match fmt {
                    "sha1" => Ok(ObjectFormat::Sha1),
                    "sha256" => Ok(ObjectFormat::Sha256),
                    other => bail!("unsupported extensions.objectformat `{other}`"),
                }
            }
        }
    }
}

/// Whether `bare_dir` uses a non-`files` Git ref backend (such as `reftable`), where refs are not
/// stored as loose files under `refs/heads/` plus `packed-refs`.
fn uses_non_files_ref_storage_with_config(bare_dir: &Path, cfg: &RepoConfig) -> bool {
    bare_dir.join("reftable").is_dir()
        || bare_dir.join("refs/heads").is_file()
        || matches!(
            read_loose_ref_file(&bare_dir.join("HEAD"), ObjectFormat::Sha1),
            LooseRef::Symref(ref target) if target.as_slice() == b"refs/heads/.invalid"
        )
        || cfg.uses_non_files_refstorage()
}

fn uses_non_files_ref_storage(bare_dir: &Path) -> bool {
    let cfg = read_repo_config(bare_dir).unwrap_or_default();
    uses_non_files_ref_storage_with_config(bare_dir, &cfg)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefRule {
    Full,
    Refs,
    Tags,
    Heads,
    Remotes,
    RemotesHead,
}

const ALL_REF_RULES: [RefRule; 6] = [
    RefRule::Refs,
    RefRule::Tags,
    RefRule::Heads,
    RefRule::Remotes,
    RefRule::RemotesHead,
    RefRule::Full,
];

impl RefRule {
    fn expand(self, short: &str) -> String {
        match self {
            Self::Full => short.to_string(),
            Self::Refs => format!("refs/{short}"),
            Self::Tags => format!("refs/tags/{short}"),
            Self::Heads => format!("refs/heads/{short}"),
            Self::Remotes => format!("refs/remotes/{short}"),
            Self::RemotesHead => format!("refs/remotes/{short}/HEAD"),
        }
    }
}

fn ref_shortening_candidates(full_ref: &str) -> [(RefRule, Option<&str>); 3] {
    [
        (RefRule::Heads, full_ref.strip_prefix("refs/heads/")),
        (RefRule::Tags, full_ref.strip_prefix("refs/tags/")),
        (RefRule::Refs, full_ref.strip_prefix("refs/")),
    ]
}

/// Whether `s` looks like a full or abbreviated commit OID (`4..=64` ASCII hex digits), matching
/// Git's `MINIMUM_ABBREV` (4) through SHA-256 length (64).
pub(crate) fn is_sha_like(s: &str) -> bool {
    (4..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the first `/`-delimited segment of `s` looks like a commit OID.
pub(crate) fn starts_with_sha_segment(s: &str) -> bool {
    let first = s.split('/').next().unwrap_or_default();
    is_sha_like(first)
}

/// Proper `/`-delimited prefixes of `short` whose existence in a higher browse-router tier would
/// shadow `short`:
/// - For `RefRule::Refs` (fallback tier): any proper prefix in `primary` (`refs/heads/*`,
///   `refs/tags/*`) or `canonical` (`refs/*`).
/// - For `RefRule::Heads` / `RefRule::Tags` (primary tier): any proper prefix in `canonical`
///   (`refs/*`), which only applies when `short` starts with `refs/`.
fn higher_tier_prefix_shadow_refs(matched_rule: RefRule, short: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (idx, b) in short.bytes().enumerate() {
        if b == b'/' {
            if let Some(prefix) = short.get(..idx).filter(|p| !p.is_empty()) {
                if matched_rule == RefRule::Refs {
                    out.push(format!("refs/heads/{prefix}"));
                    out.push(format!("refs/tags/{prefix}"));
                }
                if prefix.starts_with("refs/") {
                    out.push(prefix.to_string());
                }
            }
        }
    }
    out
}

/// Ref namespace prefixes (ending with `/`) where any descendant ref would live in the same or
/// higher browse-router tier as `short` and hijack `<short>/<path>` browse URLs via
/// longest-prefix matching:
/// - `primary` descendants: `refs/heads/<short>/` and `refs/tags/<short>/`.
/// - `canonical` descendants: `<short>/` when `short` is `"refs"` or starts with `"refs/"`.
/// - `fallback` descendants (when `short` is in `fallback`, i.e. `RefRule::Refs`): `refs/<short>/`.
fn descendant_collision_prefixes(matched_rule: RefRule, short: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(4);
    out.push(format!("refs/heads/{short}/"));
    out.push(format!("refs/tags/{short}/"));
    if short == "refs" || short.starts_with("refs/") {
        out.push(format!("{short}/"));
    }
    if matched_rule == RefRule::Refs {
        let refs_prefix = format!("refs/{short}/");
        if !out.contains(&refs_prefix) {
            out.push(refs_prefix);
        }
    }
    out
}

/// Collect all `refs/...` patterns for `git for-each-ref` that could collide with any shortened
/// candidate of `full_ref` (exact `ref_rev_parse_rules` collisions, higher-tier prefix shadows,
/// and same/higher-tier descendant collisions).
fn ref_collision_patterns(full_ref: &str, object_format: ObjectFormat) -> Vec<String> {
    let mut out = BTreeSet::new();
    for (matched_rule, maybe_short) in ref_shortening_candidates(full_ref) {
        let Some(short) = maybe_short.filter(|s| !s.is_empty()) else {
            continue;
        };
        if short_ref_needs_qualification(short, object_format) {
            continue;
        }
        if matched_rule == RefRule::Refs && starts_with_sha_segment(short) {
            continue;
        }
        for rule in ALL_REF_RULES.iter().copied().filter(|&r| r != matched_rule) {
            let expanded = rule.expand(short);
            if expanded.starts_with("refs/")
                && is_valid_git_refname(expanded.as_bytes(), false)
                && !expanded.starts_with('-')
            {
                out.insert(expanded);
            }
        }
        for shadow in higher_tier_prefix_shadow_refs(matched_rule, short) {
            if is_valid_git_refname(shadow.as_bytes(), false) && !shadow.starts_with('-') {
                out.insert(shadow);
            }
        }
        for prefix in descendant_collision_prefixes(matched_rule, short) {
            if let Some(dir_ref) = prefix.strip_suffix('/') {
                if dir_ref.starts_with("refs/")
                    && is_valid_git_refname(dir_ref.as_bytes(), false)
                    && !dir_ref.starts_with('-')
                {
                    out.insert(dir_ref.to_string());
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Return `true` when `short` cannot safely round-trip unqualified through Git revision parsing
/// (`rev-parse <short>^{commit}`) or browse URL routing (`<ref>/<path>`): Git parses full-length
/// hex OIDs before `ref_rev_parse_rules`, treats `@` as `HEAD`, rejects or misinterprets leading
/// `-` as an option, and `refs` collides with canonical `refs/...` browse routes whenever any
/// ref exists under `refs/`.
fn short_ref_needs_qualification(short: &str, object_format: ObjectFormat) -> bool {
    object_format.is_valid_oid(short) || short == "@" || short == "refs" || short.starts_with('-')
}

#[derive(Clone, Copy)]
enum RefProbe<'a> {
    Exact(&'a str),
    DescendantPrefix(&'a str),
}

fn has_string_with_prefix(set: &BTreeSet<String>, prefix: &str) -> bool {
    set.range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .next()
        .is_some_and(|entry| entry.starts_with(prefix))
}

/// Shorten `full_ref` to the shortest router-accepted name that Git resolves unambiguously under
/// `ref_rev_parse_rules` without colliding with full-length object IDs, reserved revision syntax,
/// SHA-prefixed browse URLs, higher-tier browse-URL prefixes, or same/higher-tier descendants.
fn shorten_ref_unambiguous(
    full_ref: &str,
    object_format: ObjectFormat,
    mut probe: impl FnMut(RefProbe<'_>) -> bool,
) -> String {
    if full_ref.is_empty() {
        return "main".into();
    }
    for (matched_rule, maybe_short) in ref_shortening_candidates(full_ref) {
        let Some(short) = maybe_short.filter(|s| !s.is_empty()) else {
            continue;
        };
        if short_ref_needs_qualification(short, object_format) {
            continue;
        }
        if matched_rule == RefRule::Refs && starts_with_sha_segment(short) {
            continue;
        }
        let collides = ALL_REF_RULES
            .iter()
            .copied()
            .filter(|&rule| rule != matched_rule)
            .any(|rule| probe(RefProbe::Exact(&rule.expand(short))))
            || higher_tier_prefix_shadow_refs(matched_rule, short)
                .iter()
                .any(|s| probe(RefProbe::Exact(s)))
            || descendant_collision_prefixes(matched_rule, short)
                .iter()
                .any(|prefix| probe(RefProbe::DescendantPrefix(prefix)));
        if !collides {
            return short.to_string();
        }
    }
    full_ref.to_string()
}

fn parse_packed_ref_names(content: &[u8], object_format: ObjectFormat) -> BTreeSet<Vec<u8>> {
    content
        .split(|&b| b == b'\n')
        .filter_map(|line| parse_packed_ref_record(line, object_format))
        .map(|(_, refname)| refname.to_vec())
        .collect()
}

fn dir_has_entries(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut rd) => rd.next().is_some(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Shortens multiple full refnames against a `files`-backend repo while parsing `packed-refs`
/// at most once and skipping loose probes under empty/missing `refs/tags` and `refs/remotes`.
struct FilesRefShortener<'a> {
    bare_dir: &'a Path,
    object_format: ObjectFormat,
    has_loose_tags: bool,
    has_loose_remotes: bool,
    packed_refs: Option<BTreeSet<Vec<u8>>>,
}

impl<'a> FilesRefShortener<'a> {
    fn new(bare_dir: &'a Path, object_format: ObjectFormat) -> Self {
        Self {
            bare_dir,
            object_format,
            has_loose_tags: dir_has_entries(&bare_dir.join("refs/tags")),
            has_loose_remotes: dir_has_entries(&bare_dir.join("refs/remotes")),
            packed_refs: None,
        }
    }

    fn ensure_packed_refs(&mut self) -> &BTreeSet<Vec<u8>> {
        let fmt = self.object_format;
        let bare_dir = self.bare_dir;
        self.packed_refs.get_or_insert_with(|| {
            std::fs::read(bare_dir.join("packed-refs"))
                .ok()
                .map_or_else(BTreeSet::new, |bytes| parse_packed_ref_names(&bytes, fmt))
        })
    }

    fn has_packed_ref(&mut self, full_ref: &[u8]) -> bool {
        self.ensure_packed_refs().contains(full_ref)
    }

    fn skip_loose_for_ref(&self, full_ref: &[u8]) -> bool {
        (!self.has_loose_tags && full_ref.starts_with(b"refs/tags/"))
            || (!self.has_loose_remotes && full_ref.starts_with(b"refs/remotes/"))
    }

    fn ref_exists_bytes(&mut self, candidate: &[u8]) -> bool {
        if self.skip_loose_for_ref(candidate) {
            return is_valid_git_refname(candidate, true) && self.has_packed_ref(candidate);
        }
        match follow_loose_ref_chain(self.bare_dir, candidate, MAX_SYMREF_DEPTH, self.object_format) {
            LooseChainOutcome::Oid(_) => true,
            LooseChainOutcome::CheckPacked(target) => target.starts_with(b"refs/") && self.has_packed_ref(&target),
            LooseChainOutcome::Invalid | LooseChainOutcome::Unreadable { .. } => false,
        }
    }

    fn has_loose_ref_under(&mut self, dir: &Path, ref_prefix: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let fname = entry.file_name();
            let Some(fname_bytes) = path_to_raw_bytes(Path::new(&fname)) else {
                continue;
            };
            if !is_valid_git_ref_component(fname_bytes) {
                continue;
            }
            let mut child_ref =
                Vec::with_capacity(ref_prefix.len().saturating_add(1).saturating_add(fname_bytes.len()));
            child_ref.extend_from_slice(ref_prefix);
            child_ref.push(b'/');
            child_ref.extend_from_slice(fname_bytes);
            if ft.is_dir() {
                if self.has_loose_ref_under(&entry.path(), &child_ref) {
                    return true;
                }
            } else if (ft.is_file() || ft.is_symlink())
                && is_valid_git_refname(&child_ref, false)
                && self.ref_exists_bytes(&child_ref)
            {
                return true;
            }
        }
        false
    }

    fn has_ref_under(&mut self, prefix: &str) -> bool {
        let Some(dir_ref) = prefix.strip_suffix('/') else {
            return false;
        };
        if dir_ref != "refs" && (!dir_ref.starts_with("refs/") || !is_valid_git_refname(dir_ref.as_bytes(), false)) {
            return false;
        }
        if !self.skip_loose_for_ref(prefix.as_bytes()) {
            if let Some(dir) = join_ref_path(self.bare_dir, dir_ref.as_bytes()) {
                if self.has_loose_ref_under(&dir, dir_ref.as_bytes()) {
                    return true;
                }
            }
        }
        let bare_dir = self.bare_dir;
        let object_format = self.object_format;
        let has_loose_tags = self.has_loose_tags;
        let has_loose_remotes = self.has_loose_remotes;
        let set = self.ensure_packed_refs();
        for entry in set.range::<[u8], _>((Bound::Included(prefix.as_bytes()), Bound::Unbounded)) {
            if !entry.starts_with(prefix.as_bytes()) {
                break;
            }
            if !is_valid_git_refname(entry, false) {
                continue;
            }
            if (!has_loose_tags && entry.starts_with(b"refs/tags/"))
                || (!has_loose_remotes && entry.starts_with(b"refs/remotes/"))
            {
                return true;
            }
            match follow_loose_ref_chain(bare_dir, entry, MAX_SYMREF_DEPTH, object_format) {
                LooseChainOutcome::Oid(_) => return true,
                LooseChainOutcome::CheckPacked(target) if target.starts_with(b"refs/") && set.contains(&target) => {
                    return true;
                }
                LooseChainOutcome::CheckPacked(_)
                | LooseChainOutcome::Invalid
                | LooseChainOutcome::Unreadable { .. } => {}
            }
        }
        false
    }

    fn probe(&mut self, probe: RefProbe<'_>) -> bool {
        match probe {
            RefProbe::Exact(candidate) => self.ref_exists_bytes(candidate.as_bytes()),
            RefProbe::DescendantPrefix(prefix) => self.has_ref_under(prefix),
        }
    }

    fn shorten(&mut self, full_ref: &str) -> String {
        let fmt = self.object_format;
        shorten_ref_unambiguous(full_ref, fmt, |probe| self.probe(probe))
    }
}

/// Shorten `full_ref` against `bare_dir` using the pure-Rust `files` backend when applicable and
/// `git` subprocesses on non-`files` ref backends (e.g. `reftable`).
pub(crate) fn shorten_ref_in_bare(bare_dir: &Path, full_ref: &str) -> String {
    let cfg = read_repo_config(bare_dir);
    let non_files = cfg.as_ref().map_or_else(
        |_| uses_non_files_ref_storage(bare_dir),
        |c| uses_non_files_ref_storage_with_config(bare_dir, c),
    );
    let object_format = cfg.and_then(|c| c.object_format()).unwrap_or(ObjectFormat::Sha1);
    if non_files {
        shorten_ref_via_git(bare_dir, full_ref, object_format)
    } else {
        FilesRefShortener::new(bare_dir, object_format).shorten(full_ref)
    }
}

fn git_root_ref_exists(bare_s: &str, candidate: &str) -> bool {
    !candidate.contains('/')
        && is_valid_git_refname(candidate.as_bytes(), true)
        && !candidate.starts_with('-')
        && run_git(
            &["--git-dir", bare_s, "show-ref", "--verify", "--quiet", "--", candidate],
            None,
        )
        .is_ok()
}

/// Shorten an existing `refs/...` entry using `existing_refs` and Git's `%(refname:short)` as an
/// exact oracle for root-ref (`RefRule::Full`) collisions, avoiding per-ref `git show-ref` spawns.
fn shorten_ref_with_git_short(
    full_ref: &str,
    git_short: &str,
    object_format: ObjectFormat,
    existing_refs: &BTreeSet<String>,
) -> String {
    shorten_ref_unambiguous(full_ref, object_format, |probe| match probe {
        RefProbe::Exact(candidate) => {
            if candidate.starts_with("refs/") {
                existing_refs.contains(candidate)
            } else if candidate == git_short {
                // Git's `%(refname:short)` checks rule 0 (exact root ref) before every shorter
                // rule, so choosing `candidate` proves no root ref shares that name.
                false
            } else {
                // If Git already qualified `full_ref` past `candidate`, a strictly higher
                // `ref_rev_parse_rules` entry matched (guaranteed collision under `ALL_REF_RULES`).
                // Otherwise `candidate` is a multi-segment fallback (e.g. `heads/<x>`) that
                // cannot collide with a single-level root ref.
                git_short.len() > candidate.len()
            }
        }
        RefProbe::DescendantPrefix(prefix) => has_string_with_prefix(existing_refs, prefix),
    })
}

fn shorten_ref_via_git(bare_dir: &Path, full_ref: &str, object_format: ObjectFormat) -> String {
    let bare_s = bare_dir.to_string_lossy();
    let mut refs_patterns = ref_collision_patterns(full_ref, object_format);
    if !refs_patterns.is_empty()
        && full_ref.starts_with("refs/")
        && is_valid_git_refname(full_ref.as_bytes(), false)
        && !full_ref.starts_with('-')
        && !refs_patterns.iter().any(|p| p == full_ref)
    {
        refs_patterns.push(full_ref.to_string());
    }
    let mut existing = BTreeSet::new();
    let mut git_short: Option<String> = None;
    if !refs_patterns.is_empty() {
        let mut args: Vec<&str> = vec![
            "--git-dir",
            &bare_s,
            "for-each-ref",
            "--format=%(refname)%00%(refname:short)",
            "--",
        ];
        args.extend(refs_patterns.iter().map(String::as_str));
        if let Ok(stdout) = run_git_bytes(&args, None, &[]) {
            for raw_line in stdout.split(|&b| b == b'\n') {
                let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                let mut fields = line.splitn(2, |&b| b == 0);
                let Some(ref_bytes) = fields.next().filter(|b| !b.is_empty()) else {
                    continue;
                };
                let ref_str = String::from_utf8_lossy(ref_bytes).into_owned();
                if ref_str == full_ref {
                    if let Some(short_bytes) = fields.next().filter(|b| !b.is_empty()) {
                        git_short = Some(String::from_utf8_lossy(short_bytes).into_owned());
                    }
                }
                existing.insert(ref_str);
            }
        }
    }
    if let Some(short) = git_short.as_deref() {
        shorten_ref_with_git_short(full_ref, short, object_format, &existing)
    } else {
        shorten_ref_unambiguous(full_ref, object_format, |probe| match probe {
            RefProbe::Exact(candidate) => {
                if candidate.starts_with("refs/") {
                    existing.contains(candidate)
                } else {
                    git_root_ref_exists(&bare_s, candidate)
                }
            }
            RefProbe::DescendantPrefix(prefix) => has_string_with_prefix(&existing, prefix),
        })
    }
}

struct GitRefInventory {
    all_refs: BTreeSet<String>,
    short_by_full: BTreeMap<String, String>,
    head_entries: Vec<(String, String)>,
}

fn parse_for_each_ref_entries(stdout: &[u8], object_format: ObjectFormat) -> GitRefInventory {
    let mut all_refs = BTreeSet::new();
    let mut short_by_full = BTreeMap::new();
    let mut head_entries = Vec::new();
    for raw_line in stdout.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let mut fields = line.splitn(3, |&b| b == 0);
        let (Some(full_ref), Some(short_bytes), Some(oid_bytes)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if !full_ref.is_empty() {
            let full_owned = String::from_utf8_lossy(full_ref).into_owned();
            if !short_bytes.is_empty() {
                short_by_full.insert(full_owned.clone(), String::from_utf8_lossy(short_bytes).into_owned());
            }
            all_refs.insert(full_owned);
        }
        let Some(branch_bytes) = full_ref.strip_prefix(b"refs/heads/") else {
            continue;
        };
        if !is_valid_branch_name(branch_bytes) {
            continue;
        }
        let (Ok(full_ref_str), Ok(short_str), Ok(oid)) = (
            std::str::from_utf8(full_ref),
            std::str::from_utf8(short_bytes),
            std::str::from_utf8(oid_bytes),
        ) else {
            continue;
        };
        if object_format.is_valid_oid(oid.trim()) {
            head_entries.push((full_ref_str.to_string(), short_str.to_string()));
        }
    }
    GitRefInventory {
        all_refs,
        short_by_full,
        head_entries,
    }
}

fn read_git_ref_inventory(bare_dir: &Path, object_format: ObjectFormat) -> Result<GitRefInventory> {
    let bare_s = bare_dir.to_string_lossy();
    let stdout = run_git_bytes(
        &[
            "--git-dir",
            &bare_s,
            "for-each-ref",
            "--format=%(refname)%00%(refname:short)%00%(objectname)",
            "refs",
        ],
        None,
        &[],
    )?;
    Ok(parse_for_each_ref_entries(&stdout, object_format))
}

fn list_branch_names_from_inventory(inventory: &GitRefInventory, object_format: ObjectFormat) -> Vec<String> {
    inventory
        .head_entries
        .iter()
        .map(|(full_ref, git_short)| {
            shorten_ref_with_git_short(full_ref, git_short, object_format, &inventory.all_refs)
        })
        .collect()
}

fn list_repo_refs_via_git(bare_dir: &Path, object_format: Option<ObjectFormat>) -> (String, String, Vec<String>) {
    let full_ref = read_default_ref_via_git(bare_dir).unwrap_or_else(|| "refs/heads/main".into());
    let Some(fmt) = object_format else {
        let short = shorten_ref_via_git(bare_dir, &full_ref, ObjectFormat::Sha1);
        return (short, full_ref, Vec::new());
    };
    let Ok(inventory) = read_git_ref_inventory(bare_dir, fmt) else {
        let short = shorten_ref_via_git(bare_dir, &full_ref, fmt);
        return (short, full_ref, Vec::new());
    };
    let short = if let Some(git_short) = inventory.short_by_full.get(&full_ref) {
        shorten_ref_with_git_short(&full_ref, git_short, fmt, &inventory.all_refs)
    } else {
        let bare_s = bare_dir.to_string_lossy();
        shorten_ref_unambiguous(&full_ref, fmt, |probe| match probe {
            RefProbe::Exact(candidate) => {
                if candidate.starts_with("refs/") {
                    inventory.all_refs.contains(candidate)
                } else {
                    git_root_ref_exists(&bare_s, candidate)
                }
            }
            RefProbe::DescendantPrefix(prefix) => has_string_with_prefix(&inventory.all_refs, prefix),
        })
    };
    let branches = list_branch_names_from_inventory(&inventory, fmt);
    (short, full_ref, branches)
}

fn read_default_ref_via_git(bare_dir: &Path) -> Option<String> {
    run_git(
        &["--git-dir", &bare_dir.to_string_lossy(), "symbolic-ref", "HEAD"],
        None,
    )
    .ok()
    .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
    .filter(|s| !s.is_empty())
}

fn read_branch_heads_via_git(bare_dir: &Path, object_format: ObjectFormat) -> Result<BTreeMap<String, String>> {
    let bare_s = bare_dir.to_string_lossy();
    let stdout = run_git_bytes(
        &[
            "--git-dir",
            &bare_s,
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            "refs/heads",
        ],
        None,
        &[],
    )?;
    let mut heads = BTreeMap::new();
    for raw_line in stdout.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some(sep) = line.iter().position(|&b| b == 0) else {
            continue;
        };
        let Some((full_ref, rest)) = line.split_at_checked(sep) else {
            continue;
        };
        let Some(oid_bytes) = rest.get(1..) else {
            continue;
        };
        let Some(branch_bytes) = full_ref.strip_prefix(b"refs/heads/") else {
            continue;
        };
        if !is_valid_branch_name(branch_bytes) {
            continue;
        }
        let (Ok(branch), Ok(oid)) = (std::str::from_utf8(branch_bytes), std::str::from_utf8(oid_bytes)) else {
            continue;
        };
        let oid = oid.trim();
        if object_format.is_valid_oid(oid) {
            heads.insert(branch.to_string(), oid.to_ascii_lowercase());
        }
    }
    Ok(heads)
}

fn branch_head_sha_via_git(bare_dir: &Path, repo: &str, branch: &str, object_format: ObjectFormat) -> Result<String> {
    let full_ref = format!("refs/heads/{branch}");
    let out = run_git(
        &[
            "--git-dir",
            &bare_dir.to_string_lossy(),
            "show-ref",
            "--verify",
            "--hash",
            "--",
            &full_ref,
        ],
        None,
    )
    .with_context(|| format!("branch `{branch}` not found in `{repo}`"))?;
    let sha = out.trim();
    if !object_format.is_valid_oid(sha) {
        bail!("invalid object id `{sha}` for branch `{branch}` in `{repo}`");
    }
    Ok(sha.to_ascii_lowercase())
}

/// Read the full symbolic `HEAD` refname from a `files`-backend bare repo without spawning `git`.
///
/// Mirrors `git symbolic-ref HEAD` (following chained symbolic refs with cycle and depth
/// protection), returning `None` on detached, missing, cyclic, corrupt, or unreadable `HEAD`.
fn read_default_ref_files(bare_dir: &Path, object_format: ObjectFormat) -> Option<String> {
    let LooseRef::Symref(mut current) = read_loose_ref_file(&bare_dir.join("HEAD"), object_format) else {
        return None;
    };
    if !current.starts_with(b"refs/") {
        return None;
    }
    let mut visited = BTreeSet::new();
    visited.insert(b"HEAD".to_vec());

    // Reading `HEAD` already consumed 1 of Git's `SYMREF_MAXDEPTH` (5) lookups.
    for _ in 0..MAX_SYMREF_DEPTH.saturating_sub(1) {
        if !is_valid_git_refname(&current, true) || !visited.insert(current.clone()) {
            return None;
        }
        let loose = join_ref_path(bare_dir, &current)
            .map_or(LooseRef::Missing, |path| read_loose_ref_file(&path, object_format));
        match loose {
            LooseRef::Symref(next) => current = next,
            LooseRef::Invalid | LooseRef::Unreadable(_) => return None,
            LooseRef::Oid(_) | LooseRef::Missing => {
                return Some(String::from_utf8_lossy(&current).into_owned());
            }
        }
    }
    None
}

/// Parse a single `packed-refs` line as raw bytes into `(oid, refname_bytes)`.
/// Skips blank lines, `#` comments, peeled `^` lines, and malformed rows without requiring
/// the entire file to be valid UTF-8.
fn parse_packed_ref_record(raw_line: &[u8], object_format: ObjectFormat) -> Option<(&str, &[u8])> {
    let line = raw_line.trim_ascii();
    if line.is_empty() || line.starts_with(b"#") || line.starts_with(b"^") {
        return None;
    }
    let sep = line.iter().position(u8::is_ascii_whitespace)?;
    let (oid_bytes, rest) = line.split_at_checked(sep)?;
    let oid = std::str::from_utf8(oid_bytes).ok()?;
    if !object_format.is_valid_oid(oid) {
        return None;
    }
    let refname = rest.trim_ascii();
    if refname.is_empty() {
        return None;
    }
    Some((oid, refname))
}

/// Insert `refs/heads/*` entries from `packed-refs` bytes into `heads` only when not already
/// shadowed by a loose OID, loose symref, or suppressed (corrupt/unreadable) loose ref.
fn merge_packed_refs_heads(
    content: &[u8],
    object_format: ObjectFormat,
    heads: &mut BTreeMap<String, String>,
    symrefs: &BTreeMap<String, Vec<u8>>,
    suppressed: &BTreeSet<String>,
) {
    for raw_line in content.split(|&b| b == b'\n') {
        let Some((oid, refname)) = parse_packed_ref_record(raw_line, object_format) else {
            continue;
        };
        let Some(branch_bytes) = refname.strip_prefix(b"refs/heads/") else {
            continue;
        };
        if !is_valid_branch_name(branch_bytes) {
            continue;
        }
        let Ok(branch) = std::str::from_utf8(branch_bytes) else {
            continue;
        };
        if !heads.contains_key(branch) && !symrefs.contains_key(branch) && !suppressed.contains(branch) {
            heads.insert(branch.to_string(), oid.to_ascii_lowercase());
        }
    }
}

/// Look up a single exact refname (e.g. `refs/heads/main` or non-UTF-8 bytes) in `packed-refs`.
fn find_packed_ref(bare_dir: &Path, full_ref: &[u8], object_format: ObjectFormat) -> Result<Option<String>> {
    let content = match std::fs::read(bare_dir.join("packed-refs")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("reading packed-refs"),
    };
    for raw_line in content.split(|&b| b == b'\n') {
        if let Some((oid, refname)) = parse_packed_ref_record(raw_line, object_format) {
            if refname == full_ref {
                return Ok(Some(oid.to_ascii_lowercase()));
            }
        }
    }
    Ok(None)
}

/// Look up a set of exact full refnames (e.g. `refs/heads/main` or raw non-UTF-8 bytes) in
/// `packed-refs` in a single pass.
fn find_packed_refs(
    bare_dir: &Path,
    targets: &BTreeSet<&[u8]>,
    object_format: ObjectFormat,
) -> Result<BTreeMap<Vec<u8>, String>> {
    let mut found = BTreeMap::new();
    if targets.is_empty() {
        return Ok(found);
    }
    let content = match std::fs::read(bare_dir.join("packed-refs")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e).context("reading packed-refs"),
    };
    for raw_line in content.split(|&b| b == b'\n') {
        if let Some((oid, refname)) = parse_packed_ref_record(raw_line, object_format) {
            if targets.contains(refname) {
                found.insert(refname.to_vec(), oid.to_ascii_lowercase());
                if found.len() == targets.len() {
                    break;
                }
            }
        }
    }
    Ok(found)
}

/// Recursively walk loose `refs/heads/**` files before reading `packed-refs`.
fn walk_loose_heads(
    dir: &Path,
    prefix: &str,
    object_format: ObjectFormat,
    heads: &mut BTreeMap<String, String>,
    symrefs: &mut BTreeMap<String, Vec<u8>>,
    suppressed: &mut BTreeSet<String>,
) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let fname_os = entry.file_name();
        let Some(fname) = fname_os.to_str() else {
            continue;
        };
        // Skip invalid ref path components (dot-prefixed, `.lock`, `..`, `@{`, forbidden bytes).
        if !is_valid_git_ref_component(fname.as_bytes()) {
            continue;
        }
        let path = entry.path();
        let rel = if prefix.is_empty() {
            fname.to_string()
        } else {
            format!("{prefix}/{fname}")
        };
        if ft.is_dir() {
            walk_loose_heads(&path, &rel, object_format, heads, symrefs, suppressed)?;
        } else if ft.is_file() || ft.is_symlink() {
            if !is_valid_branch_name(rel.as_bytes()) {
                continue;
            }
            match read_loose_ref_file(&path, object_format) {
                LooseRef::Oid(oid) => {
                    heads.insert(rel, oid);
                }
                LooseRef::Symref(target) => {
                    symrefs.insert(rel, target);
                }
                LooseRef::Invalid | LooseRef::Unreadable(_) => {
                    // A loose ref exists on disk but is corrupt or unreadable: suppress any stale
                    // packed-refs entry so callers never fall back to an older SHA.
                    suppressed.insert(rel);
                }
                LooseRef::Missing => {}
            }
        }
    }
    Ok(())
}

enum LooseChainOutcome {
    Oid(String),
    CheckPacked(Vec<u8>),
    Invalid,
    Unreadable { full_ref: Vec<u8>, err: std::io::Error },
}

/// Follow loose ref files and loose symref chains starting at `start_ref` without reading
/// `packed-refs`. Stops at the first OID, missing ref (which may live in `packed-refs`),
/// invalid/cyclic/unsafe ref, or unreadable loose ref.
fn follow_loose_ref_chain(
    bare_dir: &Path,
    start_ref: &[u8],
    max_depth: usize,
    object_format: ObjectFormat,
) -> LooseChainOutcome {
    let mut current = start_ref.to_vec();
    let mut visited = BTreeSet::new();
    for _ in 0..max_depth {
        if !is_valid_git_refname(&current, true) || !visited.insert(current.clone()) {
            return LooseChainOutcome::Invalid;
        }
        let loose = join_ref_path(bare_dir, &current)
            .map_or(LooseRef::Missing, |path| read_loose_ref_file(&path, object_format));
        match loose {
            LooseRef::Oid(oid) => return LooseChainOutcome::Oid(oid),
            LooseRef::Symref(target) => current = target,
            LooseRef::Missing => return LooseChainOutcome::CheckPacked(current),
            LooseRef::Invalid => return LooseChainOutcome::Invalid,
            LooseRef::Unreadable(err) => {
                return LooseChainOutcome::Unreadable { full_ref: current, err };
            }
        }
    }
    LooseChainOutcome::Invalid
}

/// Resolve a single full refname (e.g. `refs/heads/main`) in `bare_dir` with loose-overrides-packed
/// precedence and symref chain resolution. Only genuinely missing loose refs fall back to
/// `packed-refs`; unreadable loose refs return an error.
fn resolve_ref_in_bare(
    bare_dir: &Path,
    full_ref: &[u8],
    max_depth: usize,
    object_format: ObjectFormat,
) -> Result<Option<String>> {
    match follow_loose_ref_chain(bare_dir, full_ref, max_depth, object_format) {
        LooseChainOutcome::Oid(oid) => Ok(Some(oid)),
        LooseChainOutcome::CheckPacked(target) => find_packed_ref(bare_dir, &target, object_format),
        LooseChainOutcome::Invalid => Ok(None),
        LooseChainOutcome::Unreadable { full_ref, err } => {
            Err(err).with_context(|| format!("reading loose ref `{}`", String::from_utf8_lossy(&full_ref)))
        }
    }
}

/// Resolve a symref target collected during a full `refs/heads` scan using the already-loaded
/// `heads` / `symrefs` maps first, falling back to `bare_dir` for targets outside `refs/heads/`,
/// non-UTF-8 targets, or case-insensitive filesystem aliases.
fn resolve_scanned_symref(
    bare_dir: &Path,
    target: &[u8],
    object_format: ObjectFormat,
    heads: &BTreeMap<String, String>,
    symrefs: &BTreeMap<String, Vec<u8>>,
    suppressed: &BTreeSet<String>,
    depth: usize,
) -> Option<String> {
    if depth >= MAX_SYMREF_DEPTH || !is_valid_git_refname(target, true) {
        return None;
    }
    if let Some(branch) = target
        .strip_prefix(b"refs/heads/")
        .and_then(|b| std::str::from_utf8(b).ok())
    {
        if let Some(oid) = heads.get(branch) {
            return Some(oid.clone());
        }
        if let Some(next_target) = symrefs.get(branch) {
            return resolve_scanned_symref(
                bare_dir,
                next_target,
                object_format,
                heads,
                symrefs,
                suppressed,
                depth + 1,
            );
        }
        if suppressed.contains(branch) {
            return None;
        }
    }
    let remaining = MAX_SYMREF_DEPTH.saturating_sub(depth);
    resolve_ref_in_bare(bare_dir, target, remaining, object_format)
        .ok()
        .flatten()
}

/// Read all `refs/heads/*` branch tips in a `files`-backend `bare_dir` in pure Rust (zero `git`
/// subprocesses), walking loose refs before reading `packed-refs` so concurrent `git pack-refs`
/// (which atomically replaces `packed-refs` before unlinking loose refs) cannot expose stale SHAs.
fn read_branch_heads_files(bare_dir: &Path, object_format: ObjectFormat) -> Result<BTreeMap<String, String>> {
    read_branch_heads_files_with(bare_dir, object_format, || {})
}

fn read_branch_heads_files_with(
    bare_dir: &Path,
    object_format: ObjectFormat,
    after_loose_walk: impl FnOnce(),
) -> Result<BTreeMap<String, String>> {
    let mut heads = BTreeMap::new();
    let mut symrefs = BTreeMap::new();
    let mut suppressed = BTreeSet::new();
    walk_loose_heads(
        &bare_dir.join("refs/heads"),
        "",
        object_format,
        &mut heads,
        &mut symrefs,
        &mut suppressed,
    )?;
    after_loose_walk();
    match std::fs::read(bare_dir.join("packed-refs")) {
        Ok(content) => merge_packed_refs_heads(&content, object_format, &mut heads, &symrefs, &suppressed),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !symrefs.is_empty() {
        let resolved: Vec<(String, String)> = symrefs
            .iter()
            .filter_map(|(branch, target)| {
                // Reading `branch` itself already consumed 1 of Git's `SYMREF_MAXDEPTH` (5) lookups.
                resolve_scanned_symref(bare_dir, target, object_format, &heads, &symrefs, &suppressed, 1)
                    .map(|oid| (branch.clone(), oid))
            })
            .collect();
        for (branch, oid) in resolved {
            heads.insert(branch, oid);
        }
    }
    Ok(heads)
}

/// Resolve a requested batch of branch names in a `files`-backend `bare_dir` using the exact same
/// loose-then-packed resolution rules as [`branch_head_sha`], reading `packed-refs` at most once
/// after all loose checks finish so concurrent `git pack-refs` cannot expose stale SHAs.
fn resolve_branch_heads_files<'a>(
    bare_dir: &Path,
    branches: impl IntoIterator<Item = &'a str>,
    object_format: ObjectFormat,
) -> BTreeMap<String, String> {
    resolve_branch_heads_files_with(bare_dir, branches, object_format, || {})
}

fn resolve_branch_heads_files_with<'a>(
    bare_dir: &Path,
    branches: impl IntoIterator<Item = &'a str>,
    object_format: ObjectFormat,
    after_loose_checks: impl FnOnce(),
) -> BTreeMap<String, String> {
    let mut resolved = BTreeMap::new();
    let mut pending_packed: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen = BTreeSet::new();

    for branch in branches {
        if !seen.insert(branch) || !is_valid_branch_name(branch.as_bytes()) {
            continue;
        }
        let full_ref = format!("refs/heads/{branch}");
        match follow_loose_ref_chain(bare_dir, full_ref.as_bytes(), MAX_SYMREF_DEPTH, object_format) {
            LooseChainOutcome::Oid(oid) => {
                resolved.insert(branch.to_string(), oid);
            }
            LooseChainOutcome::CheckPacked(target) => {
                pending_packed.push((branch.to_string(), target));
            }
            LooseChainOutcome::Invalid | LooseChainOutcome::Unreadable { .. } => {}
        }
    }
    after_loose_checks();

    if !pending_packed.is_empty() {
        let targets: BTreeSet<&[u8]> = pending_packed.iter().map(|(_, target)| target.as_slice()).collect();
        // A packed-refs read failure only affects unresolved branches; preserve resolved loose heads.
        if let Ok(packed) = find_packed_refs(bare_dir, &targets, object_format) {
            for (branch, target) in pending_packed {
                if let Some(oid) = packed.get(&target) {
                    resolved.insert(branch, oid.clone());
                }
            }
        }
    }
    resolved
}

pub fn list_bare_repos(forge_dir: &Path) -> Result<Vec<BareRepo>> {
    if !forge_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(forge_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(name) = fname.strip_suffix(".git") else {
            continue;
        };
        if validate_repo_name(name).is_err() {
            continue;
        }
        let cfg = read_repo_config(&path);
        let non_files = cfg.as_ref().map_or_else(
            |_| uses_non_files_ref_storage(&path),
            |c| uses_non_files_ref_storage_with_config(&path, c),
        );
        let object_format = cfg.and_then(|c| c.object_format());
        let (default_branch, default_ref, branches) = if non_files {
            list_repo_refs_via_git(&path, object_format.ok())
        } else if let Ok(fmt) = object_format {
            let full_ref = read_default_ref_files(&path, fmt).unwrap_or_else(|| "refs/heads/main".into());
            let mut shortener = FilesRefShortener::new(&path, fmt);
            let short = shortener.shorten(&full_ref);
            let branches = read_branch_heads_files(&path, fmt).map_or_default(|m| {
                m.into_keys()
                    .map(|branch| shortener.shorten(&format!("refs/heads/{branch}")))
                    .collect()
            });
            (short, full_ref, branches)
        } else {
            ("main".into(), "refs/heads/main".into(), Vec::new())
        };
        out.push(BareRepo {
            name: name.to_string(),
            path,
            default_branch,
            default_ref,
            branches,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn init_bare_repo(forge_dir: &Path, name: &str, default_branch: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(forge_dir)?;
    let path = bare_path(forge_dir, name)?;
    if path.exists() {
        return Ok(path);
    }
    let branch = if default_branch.is_empty() {
        "main"
    } else {
        default_branch
    };
    let _ = run_git(&["init", "--bare", "-b", branch, &path.to_string_lossy()], None)?;
    // Enable git-http-backend receive-pack for tailnet pushes
    drop(run_git(
        &[
            "--git-dir",
            &path.to_string_lossy(),
            "config",
            "http.receivepack",
            "true",
        ],
        None,
    ));
    Ok(path)
}

/// Resolve a requested batch of branch names in `repo` to their live commit SHAs (zero `git`
/// subprocesses on `files` repos; single `git for-each-ref` on non-`files` backends).
pub(crate) fn resolve_branch_heads<'a>(
    forge_dir: &Path,
    repo: &str,
    branches: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, String>> {
    let bare = bare_path(forge_dir, repo)?;
    if !bare.is_dir() {
        bail!("bare repo `{repo}` does not exist");
    }
    let cfg = read_repo_config(&bare)?;
    let object_format = cfg.object_format()?;
    if uses_non_files_ref_storage_with_config(&bare, &cfg) {
        let requested: BTreeSet<&str> = branches
            .into_iter()
            .filter(|b| is_valid_branch_name(b.as_bytes()))
            .collect();
        if requested.is_empty() {
            return Ok(BTreeMap::new());
        }
        let all = read_branch_heads_via_git(&bare, object_format)?;
        return Ok(all
            .into_iter()
            .filter(|(branch, _)| requested.contains(branch.as_str()))
            .collect());
    }
    Ok(resolve_branch_heads_files(&bare, branches, object_format))
}

/// Resolve `refs/heads/{branch}` to its commit SHA (pure Rust on `files` repos;
/// `git show-ref --verify` fallback on non-`files` backends such as `reftable`).
pub fn branch_head_sha(forge_dir: &Path, repo: &str, branch: &str) -> Result<String> {
    let bare = bare_path(forge_dir, repo)?;
    if !bare.is_dir() {
        bail!("bare repo `{repo}` does not exist");
    }
    if !is_valid_branch_name(branch.as_bytes()) {
        bail!("invalid branch name `{branch}`");
    }
    let cfg = read_repo_config(&bare)?;
    let object_format = cfg.object_format()?;
    if uses_non_files_ref_storage_with_config(&bare, &cfg) {
        return branch_head_sha_via_git(&bare, repo, branch, object_format);
    }
    let full_ref = format!("refs/heads/{branch}");
    resolve_ref_in_bare(&bare, full_ref.as_bytes(), MAX_SYMREF_DEPTH, object_format)?
        .ok_or_else(|| anyhow!("branch `{branch}` not found in `{repo}`"))
}

/// The unified diff `base...head`, in a fixed format whatever the repo's or user's git config says: no colour, no
/// external diff tool or textconv, and `a/` / `b/` path prefixes (which `diff_lines` relies on to anchor comments).
pub fn pr_diff(forge_dir: &Path, repo: &str, base: &str, head: &str) -> Result<String> {
    let repo_dir = bare_path(forge_dir, repo)?;
    let range = format!("refs/heads/{base}...refs/heads/{head}");
    run_git(
        &[
            "--git-dir",
            &repo_dir.to_string_lossy(),
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &range,
        ],
        None,
    )
}

/// Env var overriding the commit author/committer name used for merges.
const COMMIT_NAME_ENV: &str = "ANVIL_COMMIT_NAME";
/// Env var overriding the commit author/committer email used for merges.
const COMMIT_EMAIL_ENV: &str = "ANVIL_COMMIT_EMAIL";
const FALLBACK_NAME: &str = "anvil";
const FALLBACK_EMAIL: &str = "anvil@local";

/// The identity anvil writes merge and squash commits as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    /// The host's identity: `ANVIL_COMMIT_NAME` / `ANVIL_COMMIT_EMAIL`, else the global git `user.name` /
    /// `user.email`, else `anvil <anvil@local>`. Each field resolves on its own.
    pub fn from_host() -> Self {
        Self::resolve(
            |key| std::env::var(key).ok(),
            |key| run_git(&["config", "--global", "--get", key], None).ok(),
        )
    }

    /// [`Self::from_host`] with injected env and global-git-config lookups.
    fn resolve(env: impl Fn(&str) -> Option<String>, git_global: impl Fn(&str) -> Option<String>) -> Self {
        let pick = |env_key: &str, git_key: &str, fallback: &str| {
            [env(env_key), git_global(git_key)]
                .into_iter()
                .flatten()
                .map(|v| v.trim().to_string())
                .find(|v| !v.is_empty())
                .unwrap_or_else(|| fallback.to_string())
        };
        Self {
            name: pick(COMMIT_NAME_ENV, "user.name", FALLBACK_NAME),
            email: pick(COMMIT_EMAIL_ENV, "user.email", FALLBACK_EMAIL),
        }
    }

    /// Whether either field fell back to the built-in `anvil <anvil@local>` default.
    fn uses_fallback(&self) -> bool {
        self.name == FALLBACK_NAME || self.email == FALLBACK_EMAIL
    }

    /// Startup warning when either field fell back to `anvil <anvil@local>`, or `None` when both are configured.
    #[must_use]
    pub fn fallback_warning(&self) -> Option<String> {
        if !self.uses_fallback() {
            return None;
        }
        Some(format!(
            "anvil: warning: merge commit identity fell back to `{} <{}>` \
             (set {COMMIT_NAME_ENV}/{COMMIT_EMAIL_ENV} or global git user.name/user.email)",
            self.name, self.email
        ))
    }

    /// Author and committer env for a `git commit`/`git merge`; overrides any `GIT_AUTHOR_*` in anvil's own env.
    fn env(&self) -> [(&'static str, &str); 4] {
        [
            ("GIT_AUTHOR_NAME", self.name.as_str()),
            ("GIT_AUTHOR_EMAIL", self.email.as_str()),
            ("GIT_COMMITTER_NAME", self.name.as_str()),
            ("GIT_COMMITTER_EMAIL", self.email.as_str()),
        ]
    }
}

/// How a PR's head lands on its base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeStrategy {
    /// One squashed commit; used for feature branches.
    Squash,
    /// A `--no-ff` merge commit that keeps the head's full ancestry; used to promote `staging`/`main`/`master`.
    NoFf,
}

impl MergeStrategy {
    pub(crate) fn for_head(head_branch: &str) -> Self {
        if matches!(head_branch, "staging" | "main" | "master") {
            Self::NoFf
        } else {
            Self::Squash
        }
    }
}

/// Words that mark a `Co-Authored-By:` trailer as an AI assistant's (matched case-insensitively).
pub(crate) const AI_COAUTHOR_MARKERS: &[&str] = &[
    "claude",
    "codex",
    "copilot",
    "antigravity",
    "anthropic",
    "openai",
    "gemini",
    "noreply@anthropic.com",
];

pub(crate) fn is_ai_coauthor(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower
        .strip_prefix("co-authored-by:")
        .is_some_and(|who| AI_COAUTHOR_MARKERS.iter().any(|m| who.contains(m)))
}

/// Whether commit `message` carries any AI `Co-Authored-By:` trailer line.
pub(crate) fn has_ai_coauthor(message: &str) -> bool {
    message.lines().any(is_ai_coauthor)
}

/// Short SHAs of commits in `base_branch..head_sha` whose commit message contains an AI `Co-Authored-By:` trailer.
pub(crate) fn ai_coauthor_commits(
    forge_dir: &Path,
    repo: &str,
    base_branch: &str,
    head_sha: &str,
) -> Result<Vec<String>> {
    let bare = bare_path(forge_dir, repo)?;
    let range = format!("refs/heads/{base_branch}..{head_sha}");
    let log = run_git(
        &[
            "--git-dir",
            &bare.to_string_lossy(),
            "log",
            "-z",
            "--format=%h%x1f%B",
            &range,
        ],
        None,
    )?;
    Ok(log
        .split('\0')
        .filter_map(|rec| {
            let (sha, body) = rec.split_once('\x1f')?;
            let sha = sha.trim();
            (!sha.is_empty() && has_ai_coauthor(body)).then(|| sha.to_string())
        })
        .collect())
}

/// Drop AI `Co-Authored-By:` trailers from a commit message, then trim trailing blank lines.
fn strip_ai_coauthors(message: &str) -> String {
    let kept: Vec<&str> = message.lines().filter(|l| !is_ai_coauthor(l)).collect();
    kept.join("\n").trim_end().to_string()
}

/// The squash commit message: `subject`, then each squashed commit's message as a `* ` bullet, AI trailers removed.
fn squash_message(subject: &str, commit_messages: &[&str]) -> String {
    let mut msg = strip_ai_coauthors(subject);
    let bullets: Vec<String> = commit_messages
        .iter()
        .map(|m| strip_ai_coauthors(m.trim()))
        .filter(|m| !m.is_empty())
        .map(|m| {
            let mut lines = m.lines();
            let first = lines.next().unwrap_or_default();
            let rest: Vec<String> = lines
                .map(|l| if l.is_empty() { String::new() } else { format!("  {l}") })
                .collect();
            let mut out = format!("* {first}");
            if !rest.is_empty() {
                out.push('\n');
                out.push_str(&rest.join("\n"));
            }
            out
        })
        .collect();
    if !bullets.is_empty() {
        msg.push_str("\n\n");
        msg.push_str(&bullets.join("\n\n"));
    }
    msg
}

/// Merge `head_branch` into `base_branch` in an isolated temporary clone and push back to bare repo.
///
/// Feature heads are squashed into one commit titled `message` (see [`MergeStrategy::for_head`]); `staging`/`main`/
/// `master` heads get a `--no-ff` merge commit so the base keeps the head's full ancestry. Commits are written as
/// `identity`, and AI `Co-Authored-By:` trailers are stripped from the squash message.
///
/// Refuses when `head_branch` no longer points at `expected_head` (the SHA whose checks were verified). The push
/// carries `ANVIL_INTERNAL_MERGE=1` so the protection hook accepts it on a protected base branch.
pub fn merge_branch(
    forge_dir: &Path,
    repo: &str,
    head_branch: &str,
    expected_head: &str,
    base_branch: &str,
    message: &str,
    identity: &CommitIdentity,
    extra_push_env: &[(&str, &std::ffi::OsStr)],
) -> Result<String> {
    static MERGE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let bare = bare_path(forge_dir, repo)?;
    if !bare.exists() {
        bail!("bare repo `{repo}` does not exist");
    }
    let seq = MERGE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "anvil-merge-{repo}-{}-{}-{seq}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let cleanup = || {
        drop(std::fs::remove_dir_all(&tmp));
    };
    let res = (|| -> Result<String> {
        let bare_s = bare.to_string_lossy().to_string();
        let tmp_s = tmp.to_string_lossy().to_string();
        let ident = identity.env();
        let _ = run_git(&["clone", "--branch", base_branch, &bare_s, &tmp_s], None)?;
        ensure_on_branch(&bare, &tmp, base_branch)?;
        let base_sha = run_git(&["rev-parse", "HEAD"], Some(&tmp))?.trim().to_string();
        let _ = run_git(&["config", "user.name", &identity.name], Some(&tmp))?;
        let _ = run_git(&["config", "user.email", &identity.email], Some(&tmp))?;
        fetch_checked(&tmp, head_branch, expected_head)?;
        let snapshot = extra_push_env.iter().find(|(k, _)| *k == "ANVIL_PROMOTION_BASE");
        let strategy = if let Some((_, base)) = snapshot {
            verify_snapshot(&tmp, expected_head, base)?;
            MergeStrategy::NoFf
        } else {
            MergeStrategy::for_head(head_branch)
        };
        match strategy {
            MergeStrategy::NoFf => {
                let _ = run_git_env(&["merge", "--no-ff", "-m", message, expected_head], Some(&tmp), &ident)?;
            }
            MergeStrategy::Squash => squash_commit(&tmp, expected_head, message, &ident)
                .with_context(|| format!("squashing `{head_branch}` into `{base_branch}`"))?,
        }
        let sha = run_git(&["rev-parse", "HEAD"], Some(&tmp))?.trim().to_string();
        if snapshot.is_some() {
            let tree = |rev: &str| run_git(&["rev-parse", &format!("{rev}^{{tree}}")], Some(&tmp));
            anyhow::ensure!(tree("HEAD")? == tree(expected_head)?, "merge differs from tested tree");
        }
        push_internal(&bare, &tmp, &sha, base_branch, &base_sha, extra_push_env)?;
        Ok(sha)
    })();
    let res = res.map_err(|err| {
        if tmp.join(".git").is_dir() && run_git(&["ls-files", "--unmerged"], Some(&tmp)).is_ok_and(|s| !s.is_empty()) {
            err.context(MergeConflict)
        } else {
            err
        }
    });
    cleanup();
    res
}

/// Fail unless clone `dir` has `branch` checked out and `branch` is a plain branch in `bare`.
///
/// `clone --branch` falls back to a same-named tag (detached HEAD) when the branch is gone, and pushing from there
/// would report success without updating the branch. A symbolic `branch` (e.g. `staging` -> `main`) would make the
/// push update its target, bypassing the checks made on the requested branch name.
fn ensure_on_branch(bare: &Path, dir: &Path, branch: &str) -> Result<()> {
    let want = format!("refs/heads/{branch}");
    let head = run_git(&["symbolic-ref", "-q", "HEAD"], Some(dir)).unwrap_or_default();
    anyhow::ensure!(head.trim() == want, "base branch `{branch}` does not exist");
    let target = run_git(&["symbolic-ref", "-q", &want], Some(bare));
    if let Ok(target) = target {
        bail!(
            "base branch `{branch}` is a symbolic ref to `{}`, refusing to merge",
            target.trim()
        );
    }
    Ok(())
}

/// Fetch `refs/heads/<head_branch>` into clone `dir` and fail with [`HeadChanged`] unless it exists at `expected_head`.
///
/// A plain `fetch origin refs/heads/<b>` DWIMs to `refs/tags/refs/heads/<b>` when the branch is gone, so the fetch uses
/// a prefix glob (globs match ref names literally) and the result is read back from the exact destination ref.
fn fetch_checked(dir: &Path, head_branch: &str, expected_head: &str) -> Result<()> {
    let refspec = format!("+refs/heads/{head_branch}*:refs/anvil-fetch/{head_branch}*");
    let _ = run_git(&["fetch", "--no-tags", "origin", &refspec], Some(dir))?;
    let local = format!("refs/anvil-fetch/{head_branch}");
    let fetched = run_git(&["show-ref", "--verify", "--hash", &local], Some(dir)).map_err(|err| {
        anyhow::Error::new(HeadChanged).context(format!("head branch `{head_branch}` is unavailable: {err:#}"))
    })?;
    if fetched.trim() != expected_head {
        return Err(anyhow::Error::new(HeadChanged).context(format!(
            "{head_branch} moved to {} after its checks were verified at {expected_head}, retry the merge",
            fetched.trim()
        )));
    }
    Ok(())
}

fn verify_snapshot(dir: &Path, head: &str, base: &std::ffi::OsStr) -> Result<()> {
    let current = run_git(&["rev-parse", "HEAD"], Some(dir))?;
    anyhow::ensure!(base == std::ffi::OsStr::new(current.trim()), "production base moved");
    let pending = run_git(
        &[
            "rev-list",
            "--first-parent",
            "refs/remotes/origin/staging",
            "--not",
            "HEAD",
        ],
        Some(dir),
    )?;
    anyhow::ensure!(pending.lines().any(|sha| sha == head), "not a pending staging snapshot");
    Ok(())
}

/// The live or fetched head differs from the commit approved for this merge.
#[derive(Debug)]
pub struct HeadChanged;

impl std::fmt::Display for HeadChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PR head changed since review or checks, refresh before merging")
    }
}

impl std::error::Error for HeadChanged {}

/// The base branch moved or was deleted between the merge clone and the push (the push lease failed).
#[derive(Debug)]
pub struct BaseMoved;

impl std::fmt::Display for BaseMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("base branch moved or was deleted during the merge, retry")
    }
}

impl std::error::Error for BaseMoved {}

/// Git left unresolved index entries. Only this failure warrants a rebase.
#[derive(Debug)]
pub struct MergeConflict;

impl std::fmt::Display for MergeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Git merge has unresolved conflicts")
    }
}

impl std::error::Error for MergeConflict {}

/// In clone `dir`, squash `head` onto the checked-out base as one commit with the [`squash_message`].
fn squash_commit(dir: &Path, head: &str, subject: &str, ident: &[(&str, &str)]) -> Result<()> {
    let range = format!("HEAD..{head}");
    let log = run_git(&["log", "--reverse", "--format=%B%x00", &range], Some(dir))?;
    let commits: Vec<&str> = log.split('\0').collect();
    let _ = run_git_env(&["merge", "--squash", head], Some(dir), ident)?;
    if run_git(&["diff", "--cached", "--quiet"], Some(dir)).is_ok() {
        bail!("no changes to squash");
    }
    let msg = squash_message(subject, &commits);
    let _ = run_git_env(&["commit", "--no-verify", "-m", &msg], Some(dir), ident)?;
    Ok(())
}

/// Push commit `sha` from clone `dir` to `branch` with `ANVIL_INTERNAL_MERGE=1`, which the protection hook accepts.
///
/// The source is `<sha>^{commit}`, so no ref named `HEAD` or named like the SHA itself (e.g. `refs/tags/<sha>`) can
/// redirect it. The lease on `base_sha` rejects the push when `branch` moved or was deleted after the clone instead of
/// recreating it. A failed push becomes [`BaseMoved`] when the lease was stale or `bare`'s `branch` no longer holds
/// `base_sha` (e.g. it moved while receive-pack ran); other failures (hook, permissions) keep their cause.
fn push_internal(
    bare: &Path,
    dir: &Path,
    sha: &str,
    branch: &str,
    base_sha: &str,
    extra_env: &[(&str, &std::ffi::OsStr)],
) -> Result<()> {
    let mut env = Vec::with_capacity(extra_env.len() + 2);
    env.push((crate::protect::INTERNAL_MERGE_ENV, std::ffi::OsStr::new("1")));
    env.push(("LC_ALL", std::ffi::OsStr::new("C")));
    env.extend_from_slice(extra_env);
    let target = format!("refs/heads/{branch}");
    let lease = format!("--force-with-lease={target}:{base_sha}");
    let refspec = format!("{sha}^{{commit}}:{target}");
    let Err(err) = run_git_env(&["push", &lease, "origin", &refspec], Some(dir), &env) else {
        return Ok(());
    };
    let live = run_git(&["show-ref", "--verify", "--hash", &target], Some(bare)).ok();
    if format!("{err:#}").contains("(stale info)") || live.as_deref().map(str::trim) != Some(base_sha) {
        return Err(anyhow::Error::new(BaseMoved).context(format!(
            "`{branch}` moved or was deleted during the merge, retry: {err:#}"
        )));
    }
    Err(err.context(format!("pushing the merge to `{branch}` failed")))
}

struct LeakRule {
    label: &'static str,
    regex: &'static str,
}

// Split literal prefixes so older fixed-string leak scanners do not flag this file.
const LEAK_RULES: &[LeakRule] = &[
    LeakRule {
        label: "github-classic-token",
        regex: concat!("gh", "p_", "[A-Za-z0-9]{20,}"),
    },
    LeakRule {
        label: "github-pat",
        regex: concat!("github_", "pat_", "[A-Za-z0-9_]{20,}"),
    },
    LeakRule {
        label: "anthropic-key",
        regex: concat!("sk-", "ant-", "[A-Za-z0-9_-]{20,}"),
    },
    LeakRule {
        label: "openai-project-key",
        regex: concat!("sk-", "proj-", "[A-Za-z0-9_-]{20,}"),
    },
    LeakRule {
        label: "slack-token",
        regex: concat!("xox", "[baprs]-[A-Za-z0-9-]{20,}"),
    },
    LeakRule {
        label: "aws-access-key",
        regex: concat!("AK", "IA", "[0-9A-Z]{16}"),
    },
    LeakRule {
        label: "private-key",
        regex: concat!("-----BEGIN ", "[A-Z ]*", "PRIV", "ATE KEY-----"),
    },
];

/// Scan a tree or branch head for obvious secret leaks before mirroring to an external remote.
pub fn check_leaks(forge_dir: &Path, repo: &str, branch: &str) -> Result<Vec<String>> {
    let bare = bare_path(forge_dir, repo)?;
    let rev = format!("refs/heads/{branch}");
    let mut hits = Vec::new();
    for rule in LEAK_RULES {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .args([
                "--git-dir",
                &bare.to_string_lossy(),
                "grep",
                "-I",
                "-l",
                "-E",
                "--no-color",
                "--no-recurse-submodules",
                "-e",
                rule.regex,
                &rev,
                "--",
            ])
            .output()
            .with_context(|| format!("spawning git grep for {}", rule.label))?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines().take(5) {
                hits.push(format!("{} in {line}", rule.label));
            }
        } else if out.status.code() != Some(1) {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("git grep for {} failed ({}): {}", rule.label, out.status, stderr.trim());
        }
    }
    Ok(hits)
}

pub fn mirror_push(forge_dir: &Path, repo: &str, remote_url: &str, branch: &str, leak_check: bool) -> Result<String> {
    let bare = bare_path(forge_dir, repo)?;
    if !bare.exists() {
        return Err(anyhow!("bare repo `{repo}` does not exist"));
    }
    if leak_check {
        let hits = check_leaks(forge_dir, repo, branch)?;
        if !hits.is_empty() {
            bail!(
                "mirror push refused — potential secret leak detected: {}",
                hits.join("; ")
            );
        }
    }
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let _ = run_git(
        &["--git-dir", &bare.to_string_lossy(), "push", remote_url, &refspec],
        None,
    )?;
    branch_head_sha(forge_dir, repo, branch)
}

#[cfg(test)]
std::thread_local! {
    static TEST_GIT_CALLS: std::cell::RefCell<Option<Vec<Vec<String>>>> = const { std::cell::RefCell::new(None) };
}

fn run_git_bytes(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Result<Vec<u8>> {
    run_git_bytes_env(args, dir, env)
}

fn run_git_bytes_env<K: AsRef<std::ffi::OsStr>, V: AsRef<std::ffi::OsStr>>(
    args: &[&str],
    dir: Option<&Path>,
    env: &[(K, V)],
) -> Result<Vec<u8>> {
    #[cfg(test)]
    TEST_GIT_CALLS.with(|calls| {
        if let Some(log) = calls.borrow_mut().as_mut() {
            log.push(args.iter().map(|s| (*s).to_string()).collect());
        }
    });
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    #[cfg(test)]
    {
        // Isolate tests from host git config and OS GECOS fallback so tests that forget an explicit
        // identity fail on macOS/dev machines instead of only on clean Linux CI runners.
        let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
        cmd.env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_CONFIG_GLOBAL", null_cfg)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "user.useConfigOnly")
            .env("GIT_CONFIG_VALUE_0", "true");
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd
        .args(args)
        .output()
        .with_context(|| format!("spawning git {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_branch_names_via_git(bare_dir: &Path, object_format: ObjectFormat) -> Result<Vec<String>> {
        let inventory = read_git_ref_inventory(bare_dir, object_format)?;
        Ok(list_branch_names_from_inventory(&inventory, object_format))
    }

    struct GitCallGuard;

    impl Drop for GitCallGuard {
        fn drop(&mut self) {
            TEST_GIT_CALLS.with(|calls| {
                *calls.borrow_mut() = None;
            });
        }
    }

    fn record_git_calls<T>(f: impl FnOnce() -> T) -> (T, Vec<Vec<String>>) {
        TEST_GIT_CALLS.with(|calls| {
            *calls.borrow_mut() = Some(Vec::new());
        });
        let guard = GitCallGuard;
        let result = f();
        let recorded = TEST_GIT_CALLS.with(|calls| calls.borrow_mut().take().unwrap_or_default());
        drop(guard);
        (result, recorded)
    }

    fn repo_object_format(bare_dir: &Path) -> ObjectFormat {
        read_repo_config(bare_dir)
            .and_then(|cfg| cfg.object_format())
            .unwrap_or(ObjectFormat::Sha1)
    }

    fn read_default_branch_via_git(bare_dir: &Path) -> String {
        let full_ref = read_default_ref_via_git(bare_dir).unwrap_or_else(|| "refs/heads/main".into());
        shorten_ref_via_git(bare_dir, &full_ref, repo_object_format(bare_dir))
    }

    fn read_default_branch(bare_dir: &Path) -> String {
        let cfg = read_repo_config(bare_dir);
        let non_files = cfg.as_ref().map_or_else(
            |_| uses_non_files_ref_storage(bare_dir),
            |c| uses_non_files_ref_storage_with_config(bare_dir, c),
        );
        if non_files {
            read_default_branch_via_git(bare_dir)
        } else if let Ok(fmt) = cfg.and_then(|c| c.object_format()) {
            let full_ref = read_default_ref_files(bare_dir, fmt).unwrap_or_else(|| "refs/heads/main".into());
            FilesRefShortener::new(bare_dir, fmt).shorten(&full_ref)
        } else {
            "main".into()
        }
    }

    fn branch_heads(forge_dir: &Path, repo: &str) -> Result<BTreeMap<String, String>> {
        let bare = bare_path(forge_dir, repo)?;
        if !bare.is_dir() {
            bail!("bare repo `{repo}` does not exist");
        }
        let cfg = read_repo_config(&bare)?;
        let object_format = cfg.object_format()?;
        if uses_non_files_ref_storage_with_config(&bare, &cfg) {
            read_branch_heads_via_git(&bare, object_format)
        } else {
            read_branch_heads_files(&bare, object_format)
        }
    }

    #[test]
    fn identity_prefers_env_then_global_config_then_fallback() {
        let none = |_: &str| None;
        let env = |k: &str| match k {
            COMMIT_NAME_ENV => Some("Env Name".to_string()),
            COMMIT_EMAIL_ENV => Some("env@example.com".to_string()),
            _ => None,
        };
        let global = |k: &str| match k {
            "user.name" => Some("Host Name\n".to_string()),
            "user.email" => Some("host@example.com\n".to_string()),
            _ => None,
        };
        let id = |name: &str, email: &str| CommitIdentity {
            name: name.into(),
            email: email.into(),
        };
        assert_eq!(CommitIdentity::resolve(env, global), id("Env Name", "env@example.com"));
        assert_eq!(
            CommitIdentity::resolve(none, global),
            id("Host Name", "host@example.com")
        );
        assert_eq!(CommitIdentity::resolve(none, none), id("anvil", "anvil@local"));
        // Fields resolve independently; a blank value does not count as set.
        let partial = |k: &str| (k == COMMIT_EMAIL_ENV).then(|| "e@x".to_string());
        let blank = |k: &str| (k == "user.name").then(|| "  ".to_string());
        assert_eq!(CommitIdentity::resolve(partial, blank), id("anvil", "e@x"));
    }

    #[test]
    fn identity_fallback_warning_fires_when_either_field_falls_back() {
        let none = |_: &str| None;
        let global = |k: &str| match k {
            "user.name" => Some("Host Name\n".to_string()),
            "user.email" => Some("host@example.com\n".to_string()),
            _ => None,
        };
        let only_name = |k: &str| (k == "user.name").then(|| "Host Name".to_string());
        let only_email = |k: &str| (k == "user.email").then(|| "host@example.com".to_string());

        assert_eq!(CommitIdentity::resolve(none, global).fallback_warning(), None);

        let full_fallback = CommitIdentity::resolve(none, none);
        let warn = full_fallback.fallback_warning();
        assert!(
            warn.as_deref().is_some_and(|w| {
                w.contains("anvil <anvil@local>") && w.contains(COMMIT_NAME_ENV) && w.contains("user.name")
            }),
            "unexpected warning: {warn:?}"
        );

        let email_fallback = CommitIdentity::resolve(none, only_name);
        assert!(
            email_fallback
                .fallback_warning()
                .as_deref()
                .is_some_and(|w| w.contains("Host Name <anvil@local>")),
            "expected warning on email fallback"
        );

        let name_fallback = CommitIdentity::resolve(none, only_email);
        assert!(
            name_fallback
                .fallback_warning()
                .as_deref()
                .is_some_and(|w| w.contains("anvil <host@example.com>")),
            "expected warning on name fallback"
        );
    }

    #[test]
    fn strategy_squashes_feature_heads_only() {
        for head in ["staging", "main", "master"] {
            assert_eq!(MergeStrategy::for_head(head), MergeStrategy::NoFf);
        }
        for head in ["feat/1", "drover/issue-20", "staging-fix", "fix/main"] {
            assert_eq!(MergeStrategy::for_head(head), MergeStrategy::Squash);
        }
    }

    #[test]
    fn detects_and_strips_only_ai_coauthor_trailers() {
        let ai_lines = [
            "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
            "co-authored-by: Codex <codex@openai.com>",
            "Co-authored-by: Gemini <g@google.com>",
            "Co-Authored-By: GitHub Copilot <copilot@github.com>",
            "  Co-Authored-By: Antigravity <bot@example.com>",
            "Co-Authored-By: Bot <noreply@anthropic.com>",
            "Co-Authored-By: Anthropic Assistant <ai@example.com>",
        ];
        for line in ai_lines {
            assert!(is_ai_coauthor(line), "expected AI trailer match: {line}");
            assert!(has_ai_coauthor(&format!("Fix\n\n{line}\n")));
        }

        let clean_lines = [
            "Co-Authored-By: Jane Doe <jane@example.com>",
            "Co-Authored-By: Guy <115384744+jirathip-k@users.noreply.github.com>",
            "Mentioning Claude, Copilot, and Antigravity in the commit body is fine.",
            "Signed-off-by: Claude User <person@example.com>",
        ];
        for line in clean_lines {
            assert!(!is_ai_coauthor(line), "unexpected AI trailer match: {line}");
            assert!(!has_ai_coauthor(&format!("Fix\n\n{line}\n")));
        }

        let msg = "Fix it\n\nBody line\n\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>\n\
                   co-authored-by: Codex <codex@openai.com>\nCo-authored-by: Gemini <g@google.com>\n\
                   Co-Authored-By: Copilot <copilot@github.com>\nCo-Authored-By: Antigravity <bot@local>\n\
                   Co-Authored-By: Bot <noreply@anthropic.com>\nCo-Authored-By: Jane Doe <jane@example.com>\n";
        assert_eq!(
            strip_ai_coauthors(msg),
            "Fix it\n\nBody line\n\nCo-Authored-By: Jane Doe <jane@example.com>"
        );
        assert_eq!(
            strip_ai_coauthors("Fix\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n"),
            "Fix"
        );
    }

    #[test]
    fn squash_message_lists_commits_without_ai_trailers() {
        let commits = [
            "one\n\ndetail\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n",
            "two\n",
            "\n",
        ];
        assert_eq!(
            squash_message("Title (#20)", &commits),
            "Title (#20)\n\n* one\n\n  detail\n\n* two"
        );
        assert_eq!(squash_message("Title (#20)", &[]), "Title (#20)");
    }

    struct LeakFixture {
        base: PathBuf,
        forge: PathBuf,
        work: PathBuf,
        remote: PathBuf,
    }

    impl Drop for LeakFixture {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.base));
        }
    }

    impl LeakFixture {
        fn new(tag: &str) -> Result<Self> {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!("anvil-leak-{tag}-{}-{n}", std::process::id()));
            drop(std::fs::remove_dir_all(&base));
            let forge = base.join("forge");
            let work = base.join("work");
            let remote = base.join("remote.git");
            let bare_repo = init_bare_repo(&forge, "demo", "main")?;
            let _ = run_git(&["init", "--bare", "-b", "main", &remote.to_string_lossy()], None)?;
            std::fs::create_dir_all(&work)?;
            let origin = bare_repo.to_string_lossy().into_owned();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Test"],
                &["config", "user.email", "test@local"],
                &["remote", "add", "origin", &origin],
            ] {
                let _ = run_git(args, Some(&work))?;
            }
            Ok(Self {
                base,
                forge,
                work,
                remote,
            })
        }

        fn commit_file(&self, rel: &str, content: &str) -> Result<()> {
            let path = self.work.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, content)?;
            let _ = run_git(&["add", "-A"], Some(&self.work))?;
            let _ = run_git(&["commit", "-qm", &format!("write {rel}")], Some(&self.work))?;
            let _ = run_git(&["push", "-q", "origin", "main"], Some(&self.work))?;
            Ok(())
        }

        fn remote_url(&self) -> String {
            self.remote.to_string_lossy().into_owned()
        }

        fn bare_dir(&self) -> PathBuf {
            self.forge.join("demo.git")
        }

        fn git_bare(&self, args: &[&str]) -> Result<String> {
            let bare_s = self.bare_dir().to_string_lossy().into_owned();
            let mut full = Vec::with_capacity(args.len() + 2);
            full.push("--git-dir");
            full.push(bare_s.as_str());
            full.extend_from_slice(args);
            run_git(&full, None)
        }

        fn seed_two_commits(&self) -> Result<(String, String)> {
            self.commit_file("a.txt", "one\n")?;
            let first = run_git(&["rev-parse", "HEAD"], Some(&self.work))?.trim().to_string();
            self.commit_file("a.txt", "two\n")?;
            let second = run_git(&["rev-parse", "HEAD"], Some(&self.work))?.trim().to_string();
            assert_ne!(first, second);
            Ok((first, second))
        }

        fn demo_repo(&self) -> Result<BareRepo> {
            list_bare_repos(&self.forge)?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("expected demo"))
        }

        fn resolve_commit(&self, rev: &str) -> Result<String> {
            Ok(self
                .git_bare(&[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{rev}^{{commit}}"),
                ])?
                .trim()
                .to_string())
        }
    }

    #[test]
    fn leak_scan_allows_bare_prefixes_short_values_and_scanner_regexes() -> Result<()> {
        let fx = LeakFixture::new("false-positives")?;
        let ghp = concat!("gh", "p_");
        let gh_pat = concat!("github_", "pat_");
        let sk_ant = concat!("sk-", "ant-");
        let sk_proj = concat!("sk-", "proj-");
        let xoxb = concat!("xox", "b-");
        let slack_invalid = concat!("xox", "z-");
        let akia = concat!("AK", "IA");

        let accounts_toml = format!(
            "prefix = \"{sk_ant}\"\nalt = \"{sk_proj}\"\ngithub = \"{ghp}\"\npat = \"{gh_pat}\"\nslack = \"{xoxb}\"\naws = \"{akia}\"\n"
        );
        fx.commit_file("providers/claude/accounts.toml", &accounts_toml)?;

        let short19 = "a1B2c3D4e5F6g7H8i9J";
        assert_eq!(short19.len(), 19);
        let docs = format!(
            "# Token shapes — résumé\n\
             - bare: `{ghp}`, `{gh_pat}`, `{sk_ant}`, `{sk_proj}`, `{xoxb}`, `{akia}`\n\
             - placeholder: `{sk_ant}api03-...` / `{ghp}example_value`\n\
             - just below threshold:\n\
               - {ghp}{short19}\n\
               - {gh_pat}{short19}\n\
               - {sk_ant}{short19}\n\
               - {sk_ant}api03-1234567890123\n\
               - {sk_proj}{short19}\n\
               - {xoxb}{short19}\n\
               - {slack_invalid}123456789012345678901234567890\n\
               - {akia}1234567890ABCDE\n\
               - {akia}abcdefghijklmnop\n\
               - {akia}_EXAMPLE_KEY_1234\n\
             - non-private PEM headers:\n\
               -----BEGIN PUBLIC KEY-----\n\
               -----BEGIN CERTIFICATE-----\n\
               prose mentioning BEGIN PRIV{}ATE KEY without PEM fences\n",
            ""
        );
        fx.commit_file("docs/shapes.md", &docs)?;

        let scanner_patterns: String = LEAK_RULES
            .iter()
            .map(|r| format!("const {} = /{}/;\n", r.label.replace('-', "_"), r.regex))
            .collect();
        fx.commit_file("scripts/check-ui.mjs", &scanner_patterns)?;

        let hits = check_leaks(&fx.forge, "demo", "main")?;
        assert!(hits.is_empty(), "expected no false-positive hits, got: {hits:?}");

        let pushed_sha = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", true)?;
        let remote_sha = run_git(&["--git-dir", &fx.remote_url(), "rev-parse", "refs/heads/main"], None)?;
        assert_eq!(pushed_sha, remote_sha.trim());
        Ok(())
    }

    #[test]
    fn leak_scan_rejects_real_length_tokens_and_private_keys() -> Result<()> {
        let body20 = "a1B2c3D4e5F6g7H8i9J0";
        let body36 = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
        let cases: &[(&str, String)] = &[
            ("github-classic-token", format!("{}{body20}", concat!("gh", "p_"))),
            ("github-classic-token", format!("{}{body36}", concat!("gh", "p_"))),
            ("github-pat", format!("{}{body20}_extra", concat!("github_", "pat_"))),
            ("anthropic-key", format!("{}{body20}", concat!("sk-", "ant-"))),
            (
                "anthropic-key",
                format!("{}api03-{}", concat!("sk-", "ant-"), "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5"),
            ),
            ("openai-project-key", format!("{}{body20}", concat!("sk-", "proj-"))),
            ("slack-token", format!("{}b-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}p-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}a-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}r-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}s-1234567890-abcdefghij", concat!("xox", ""))),
            ("aws-access-key", format!("{}IOSFODNN7EXAMPLE", concat!("AK", "IA"))),
            (
                "private-key",
                concat!("-----BEGIN ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN RSA ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN OPENSSH ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN EC ", "PRIV", "ATE KEY-----").to_string(),
            ),
        ];

        let fx = LeakFixture::new("true-positives")?;
        for (idx, (expected_label, secret)) in cases.iter().enumerate() {
            fx.commit_file("secret.txt", &format!("value = \"{secret}\"\n"))?;
            let hits = check_leaks(&fx.forge, "demo", "main")?;
            assert!(
                hits.iter()
                    .any(|h| h.contains(expected_label) && h.contains("secret.txt")),
                "case {idx} ({expected_label}) did not trigger; hits={hits:?}"
            );
            assert_eq!(
                hits.len(),
                1,
                "case {idx} ({expected_label}) matched unexpected extra rules: {hits:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn mirror_push_refuses_leaked_branch_unless_disabled() -> Result<()> {
        let fx = LeakFixture::new("mirror-refuse")?;
        let token = format!("{}api03-{}", concat!("sk-", "ant-"), "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5");
        fx.commit_file("leaked.env", &format!("API_KEY={token}\n"))?;

        let err = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", true)
            .err()
            .ok_or_else(|| anyhow!("expected mirror_push to refuse leaked token"))?;
        let msg = err.to_string();
        assert!(msg.contains("mirror push refused"), "unexpected error: {msg}");
        assert!(msg.contains("anthropic-key"), "unexpected error: {msg}");
        assert!(
            run_git(
                &[
                    "--git-dir",
                    &fx.remote_url(),
                    "rev-parse",
                    "--verify",
                    "refs/heads/main",
                ],
                None
            )
            .is_err(),
            "refused push must not update remote"
        );

        let sha = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", false)?;
        let remote_sha = run_git(&["--git-dir", &fx.remote_url(), "rev-parse", "refs/heads/main"], None)?;
        assert_eq!(sha, remote_sha.trim());
        Ok(())
    }

    #[test]
    fn check_leaks_errors_on_missing_branch() -> Result<()> {
        let fx = LeakFixture::new("missing-branch")?;
        fx.commit_file("readme.txt", "hello\n")?;
        assert!(check_leaks(&fx.forge, "demo", "does-not-exist").is_err());
        Ok(())
    }

    fn unique_temp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("anvil-git-refs-{tag}-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        dir
    }

    #[test]
    fn pure_rust_ref_reader_handles_packed_refs_and_loose_overrides() -> Result<()> {
        let root = unique_temp("packed-loose");
        let forge = root.join("forge");
        let repo_dir = forge.join("demo.git");
        std::fs::create_dir_all(repo_dir.join("refs/heads/drover"))?;

        let sha_packed_main = "1111111111111111111111111111111111111111";
        let sha_loose_main = "2222222222222222222222222222222222222222";
        let sha_staging = "3333333333333333333333333333333333333333";
        let sha_nested = "4444444444444444444444444444444444444444";
        let sha_tag = "5555555555555555555555555555555555555555";
        let sha_peeled = "6666666666666666666666666666666666666666";

        std::fs::write(repo_dir.join("HEAD"), "ref: refs/heads/staging\n")?;
        std::fs::write(
            repo_dir.join("packed-refs"),
            format!(
                "# pack-refs with: peeled fully-peeled sorted\n\
                 {sha_packed_main} refs/heads/main\n\
                 {sha_staging} refs/heads/staging\n\
                 {sha_tag} refs/tags/v1.0\n\
                 ^{sha_peeled}\n\
                 not-a-sha refs/heads/malformed\n"
            ),
        )?;
        std::fs::write(repo_dir.join("refs/heads/main"), format!("{sha_loose_main}\n"))?;
        std::fs::write(repo_dir.join("refs/heads/drover/issue-62"), format!("{sha_nested}\n"))?;
        std::fs::write(
            repo_dir.join("refs/heads/drover/issue-62.lock"),
            format!("{sha_packed_main}\n"),
        )?;

        let heads = branch_heads(&forge, "demo")?;
        assert_eq!(heads.get("main").map(String::as_str), Some(sha_loose_main));
        assert_eq!(heads.get("staging").map(String::as_str), Some(sha_staging));
        assert_eq!(heads.get("drover/issue-62").map(String::as_str), Some(sha_nested));
        assert!(!heads.contains_key("malformed"));
        assert!(!heads.contains_key("drover/issue-62.lock"));

        for (branch, expected) in &heads {
            assert_eq!(branch_head_sha(&forge, "demo", branch)?, *expected, "branch={branch}");
        }
        assert!(branch_head_sha(&forge, "demo", "../HEAD").is_err());

        let repos = list_bare_repos(&forge)?;
        let repo = repos.first().ok_or_else(|| anyhow!("expected demo repo"))?;
        assert_eq!(repo.default_branch, "staging");
        assert_eq!(repo.branches, vec!["drover/issue-62", "main", "staging"]);

        std::fs::write(repo_dir.join("HEAD"), format!("{sha_loose_main}\n"))?;
        assert_eq!(read_default_branch(&repo_dir), "main");

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_resolves_symrefs_and_guards_cycles() -> Result<()> {
        let root = unique_temp("symrefs");
        let forge = root.join("forge");
        let repo_dir = forge.join("demo.git");
        std::fs::create_dir_all(repo_dir.join("refs/heads"))?;

        let sha_packed_main = "1111111111111111111111111111111111111111";
        let sha_loose_main = "2222222222222222222222222222222222222222";
        let sha_tag = "5555555555555555555555555555555555555555";
        let sha_dangling_packed = "7777777777777777777777777777777777777777";

        std::fs::write(
            repo_dir.join("packed-refs"),
            format!(
                "{sha_packed_main} refs/heads/main\n\
                 {sha_dangling_packed} refs/heads/broken-override\n\
                 {sha_tag} refs/tags/v1.0\n"
            ),
        )?;
        std::fs::write(repo_dir.join("refs/heads/main"), format!("{sha_loose_main}\n"))?;
        std::fs::write(repo_dir.join("refs/heads/alias1"), "ref: refs/heads/main\n")?;
        std::fs::write(repo_dir.join("refs/heads/alias2"), "ref: refs/heads/alias1\n")?;
        std::fs::write(repo_dir.join("refs/heads/tag-link"), "ref: refs/tags/v1.0\n")?;
        std::fs::write(repo_dir.join("refs/heads/broken-override"), "ref: refs/heads/missing\n")?;
        std::fs::write(repo_dir.join("refs/heads/loop-a"), "ref: refs/heads/loop-b\n")?;
        std::fs::write(repo_dir.join("refs/heads/loop-b"), "ref: refs/heads/loop-a\n")?;

        let heads = branch_heads(&forge, "demo")?;
        assert_eq!(heads.get("alias1").map(String::as_str), Some(sha_loose_main));
        assert_eq!(heads.get("alias2").map(String::as_str), Some(sha_loose_main));
        assert_eq!(heads.get("tag-link").map(String::as_str), Some(sha_tag));
        assert!(!heads.contains_key("broken-override"));
        assert!(!heads.contains_key("loop-a"));
        assert!(!heads.contains_key("loop-b"));

        assert_eq!(branch_head_sha(&forge, "demo", "alias2")?, sha_loose_main);
        assert_eq!(branch_head_sha(&forge, "demo", "tag-link")?, sha_tag);
        assert!(branch_head_sha(&forge, "demo", "broken-override").is_err());
        assert!(branch_head_sha(&forge, "demo", "loop-a").is_err());

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_matches_real_git_pack_refs_and_loose_updates() -> Result<()> {
        let fx = LeakFixture::new("pack-refs-compat")?;
        fx.commit_file("a.txt", "one\n")?;
        let first_main = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let _ = run_git(&["checkout", "-qb", "drover/issue-62"], Some(&fx.work))?;
        std::fs::write(fx.work.join("b.txt"), "feat\n")?;
        let _ = run_git(&["add", "-A"], Some(&fx.work))?;
        let _ = run_git(&["commit", "-qm", "feat"], Some(&fx.work))?;
        let _ = run_git(&["push", "-q", "origin", "drover/issue-62"], Some(&fx.work))?;
        let feat_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        // Pack all refs in the bare repo so loose files are removed and moved into packed-refs.
        let bare = fx.forge.join("demo.git");
        let _ = run_git(&["--git-dir", &bare.to_string_lossy(), "pack-refs", "--all"], None)?;
        assert!(bare.join("packed-refs").is_file());
        assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, first_main);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "drover/issue-62")?, feat_sha);

        // Push a new commit to `main`, creating a loose ref that overrides the packed entry.
        let _ = run_git(&["checkout", "-q", "main"], Some(&fx.work))?;
        fx.commit_file("a.txt", "two\n")?;
        let second_main = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(first_main, second_main);

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("main").map(String::as_str), Some(second_main.as_str()));
        assert_eq!(
            heads.get("drover/issue-62").map(String::as_str),
            Some(feat_sha.as_str())
        );
        assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, second_main);

        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "main");
        assert_eq!(demo.branches, vec!["drover/issue-62", "main"]);
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_matches_lock_suffix_case_sensitively() -> Result<()> {
        let fx = LeakFixture::new("lock-case")?;
        fx.commit_file("a.txt", "one\n")?;
        let old_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let new_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(old_sha, new_sha);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        // Create valid uppercase `.LOCK` branch at old_sha, pack it, then move it to new_sha (loose override).
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/build.LOCK", &old_sha],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/build.LOCK", &new_sha],
            None,
        )?;
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/mixed.Lock", &old_sha],
            None,
        )?;
        // Also place transient lowercase `.lock` files (distinct names for case-insensitive FS) that must be ignored.
        std::fs::write(bare.join("refs/heads/other.lock"), format!("{old_sha}\n"))?;
        std::fs::write(bare.join("refs/heads/build.LOCK.lock"), format!("{old_sha}\n"))?;

        let git_lock_sha = run_git(&["--git-dir", &bare_s, "rev-parse", "refs/heads/build.LOCK"], None)?
            .trim()
            .to_string();
        assert_eq!(git_lock_sha, new_sha);

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("build.LOCK").map(String::as_str), Some(new_sha.as_str()));
        assert_eq!(heads.get("mixed.Lock").map(String::as_str), Some(old_sha.as_str()));
        assert!(!heads.contains_key("other.lock"));
        assert!(!heads.contains_key("build.LOCK.lock"));
        assert_eq!(branch_head_sha(&fx.forge, "demo", "build.LOCK")?, new_sha);
        assert!(branch_head_sha(&fx.forge, "demo", "other.lock").is_err());
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_handles_non_utf8_packed_refs_records() -> Result<()> {
        let fx = LeakFixture::new("non-utf8-packed")?;
        fx.commit_file("a.txt", "one\n")?;
        let main_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &main_sha],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;

        // Append non-UTF-8 tag and branch rows directly to packed-refs (as Git permits arbitrary byte refnames).
        let packed_path = bare.join("packed-refs");
        let mut raw = std::fs::read(&packed_path)?;
        raw.extend_from_slice(main_sha.as_bytes());
        raw.extend_from_slice(b" refs/tags/bad\xff\n");
        raw.extend_from_slice(main_sha.as_bytes());
        raw.extend_from_slice(b" refs/heads/bad-\xff\n");
        std::fs::write(&packed_path, &raw)?;

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("main").map(String::as_str), Some(main_sha.as_str()));
        assert_eq!(heads.get("staging").map(String::as_str), Some(main_sha.as_str()));
        assert_eq!(heads.len(), 2);

        // Single-ref packed lookup must also succeed despite non-UTF-8 lines in packed-refs.
        assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, main_sha);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "staging")?, main_sha);

        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.branches, vec!["main", "staging"]);
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_resolves_chained_symbolic_head() -> Result<()> {
        let fx = LeakFixture::new("head-symref-chain")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let symref = |src: &str, dst: &str| run_git(&["--git-dir", &bare_s, "symbolic-ref", src, dst], None);

        // Chained symbolic HEAD -> alias -> staging (unborn target).
        let _ = symref("refs/heads/alias", "refs/heads/staging")?;
        let _ = symref("HEAD", "refs/heads/alias")?;
        let git_head = run_git(&["--git-dir", &bare_s, "symbolic-ref", "--short", "HEAD"], None)?
            .trim()
            .to_string();
        assert_eq!(git_head, "staging");
        assert_eq!(read_default_branch(&bare), git_head);
        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "staging");

        // Materialized + packed target should resolve identically.
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &sha], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        assert_eq!(read_default_branch(&bare), "staging");

        // Multi-hop chain: HEAD -> hop1 -> hop2 -> staging.
        let _ = symref("refs/heads/hop2", "refs/heads/staging")?;
        let _ = symref("refs/heads/hop1", "refs/heads/hop2")?;
        let _ = symref("HEAD", "refs/heads/hop1")?;
        let git_multi = run_git(&["--git-dir", &bare_s, "symbolic-ref", "--short", "HEAD"], None)?
            .trim()
            .to_string();
        assert_eq!(read_default_branch(&bare), git_multi);
        assert_eq!(git_multi, "staging");
        Ok(())
    }

    #[test]
    fn pure_rust_ref_reader_guards_cyclic_and_invalid_symbolic_head() -> Result<()> {
        let fx = LeakFixture::new("head-symref-cycles")?;
        let bare = fx.forge.join("demo.git");

        // Cycle protection: loop-a <-> loop-b, self-cycle HEAD -> HEAD, and back-to-HEAD cycle.
        std::fs::write(bare.join("refs/heads/loop-a"), "ref: refs/heads/loop-b\n")?;
        std::fs::write(bare.join("refs/heads/loop-b"), "ref: refs/heads/loop-a\n")?;
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/loop-a\n")?;
        assert_eq!(read_default_branch(&bare), "main");

        std::fs::write(bare.join("HEAD"), "ref: HEAD\n")?;
        assert_eq!(read_default_branch(&bare), "main");

        std::fs::write(bare.join("refs/heads/back-to-head"), "ref: HEAD\n")?;
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/back-to-head\n")?;
        assert_eq!(read_default_branch(&bare), "main");

        // Corrupt target and unsafe path traversal must also fall back to "main".
        std::fs::write(bare.join("refs/heads/corrupt"), "not-a-valid-ref\n")?;
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/corrupt\n")?;
        assert_eq!(read_default_branch(&bare), "main");

        std::fs::write(bare.join("HEAD"), "ref: ../HEAD\n")?;
        assert_eq!(read_default_branch(&bare), "main");
        Ok(())
    }

    #[cfg(unix)]
    struct RestoreMode {
        path: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            drop(std::fs::set_permissions(
                &self.path,
                std::fs::Permissions::from_mode(self.mode),
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_loose_ref_never_falls_back_to_stale_packed_ref() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let fx = LeakFixture::new("unreadable-loose")?;
        fx.commit_file("a.txt", "one\n")?;
        let old_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let new_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(old_sha, new_sha);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &old_sha], None)?;
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/dangling", &old_sha],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &new_sha], None)?;
        symlink(bare.join("does-not-exist"), bare.join("refs/heads/dangling"))?;

        let loose_feat = bare.join("refs/heads/feat");
        std::fs::set_permissions(&loose_feat, std::fs::Permissions::from_mode(0o000))?;
        let _restore = RestoreMode {
            path: loose_feat.clone(),
            mode: 0o644,
        };

        // Dangling symlink must never fall back to packed-refs (even when running as root).
        assert!(branch_head_sha(&fx.forge, "demo", "dangling").is_err());
        let heads = branch_heads(&fx.forge, "demo")?;
        assert!(!heads.contains_key("dangling"));
        assert_eq!(heads.get("main").map(String::as_str), Some(new_sha.as_str()));

        // When permissions are enforced (non-root), an unreadable loose ref must not fall back.
        if std::fs::read(&loose_feat).is_err() {
            assert!(branch_head_sha(&fx.forge, "demo", "feat").is_err());
            assert!(!heads.contains_key("feat"));
            std::fs::write(bare.join("HEAD"), "ref: refs/heads/feat\n")?;
            assert_eq!(read_default_branch(&bare), "main");
        }
        Ok(())
    }

    #[test]
    fn non_files_refstorage_detection_recognizes_reftable_markers_and_config() -> Result<()> {
        let root = unique_temp("refstorage-detect");
        let repo = root.join("demo.git");
        std::fs::create_dir_all(repo.join("refs/heads"))?;
        std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n")?;
        std::fs::write(repo.join("config"), "[core]\n\trepositoryformatversion = 0\n")?;
        assert!(!uses_non_files_ref_storage(&repo));

        std::fs::write(
            repo.join("config"),
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefstorage = reftable\n",
        )?;
        assert!(uses_non_files_ref_storage(&repo));

        std::fs::write(
            repo.join("config"),
            "[extensions]\n\trefstorage = reftable\n\trefstorage = files\n",
        )?;
        assert!(!uses_non_files_ref_storage(&repo));

        std::fs::write(repo.join("HEAD"), "ref: refs/heads/.invalid\n")?;
        assert!(uses_non_files_ref_storage(&repo));

        std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n")?;
        std::fs::create_dir_all(repo.join("reftable"))?;
        assert!(uses_non_files_ref_storage(&repo));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn reftable_repo_reads_default_branch_branches_and_head_shas() -> Result<()> {
        let fx = LeakFixture::new("reftable")?;
        fx.commit_file("a.txt", "one\n")?;
        let main_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        let _ = run_git(&["checkout", "-qb", "feat/reftable"], Some(&fx.work))?;
        std::fs::write(fx.work.join("b.txt"), "two\n")?;
        let _ = run_git(&["add", "-A"], Some(&fx.work))?;
        let _ = run_git(&["commit", "-qm", "feat"], Some(&fx.work))?;
        let _ = run_git(&["push", "-q", "origin", "feat/reftable"], Some(&fx.work))?;
        let feat_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        if run_git(
            &["--git-dir", &bare_s, "refs", "migrate", "--ref-format=reftable"],
            None,
        )
        .is_err()
        {
            // Host git predates `git refs migrate --ref-format=reftable` (Git < 2.45).
            return Ok(());
        }
        assert!(uses_non_files_ref_storage(&bare));

        assert_eq!(read_default_branch(&bare), "main");

        // An ambiguous tag sharing a branch name disambiguates both `default_branch` and
        // `branches` to `heads/main` (matching `git for-each-ref --format=%(refname:short)`).
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/tags/main", &main_sha], None)?;

        assert_eq!(read_default_branch(&bare), "heads/main");
        assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, main_sha);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "feat/reftable")?, feat_sha);
        assert!(branch_head_sha(&fx.forge, "demo", "missing").is_err());

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("main").map(String::as_str), Some(main_sha.as_str()));
        assert_eq!(heads.get("feat/reftable").map(String::as_str), Some(feat_sha.as_str()));

        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "heads/main");
        assert_eq!(demo.default_ref, "refs/heads/main");
        assert_eq!(demo.branches, vec!["feat/reftable", "heads/main"]);
        Ok(())
    }

    #[test]
    fn packed_branch_resolves_when_empty_directory_exists_at_loose_path() -> Result<()> {
        let fx = LeakFixture::new("packed-dir-at-ref")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/release", &sha], None)?;
        let _ = run_git(
            &["--git-dir", &bare_s, "symbolic-ref", "HEAD", "refs/heads/release"],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        std::fs::create_dir_all(bare.join("refs/heads/release"))?;

        let git_sha = run_git(
            &["--git-dir", &bare_s, "rev-parse", "--verify", "refs/heads/release"],
            None,
        )?
        .trim()
        .to_string();
        let git_head = run_git(&["--git-dir", &bare_s, "symbolic-ref", "--short", "HEAD"], None)?
            .trim()
            .to_string();
        assert_eq!(git_sha, sha);
        assert_eq!(git_head, "release");

        assert_eq!(branch_head_sha(&fx.forge, "demo", "release")?, sha);
        assert_eq!(read_default_branch(&bare), "release");
        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("release").map(String::as_str), Some(sha.as_str()));
        let batch = resolve_branch_heads(&fx.forge, "demo", ["release"])?;
        assert_eq!(batch.get("release").map(String::as_str), Some(sha.as_str()));
        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "release");
        assert!(demo.branches.iter().any(|b| b == "release"));
        Ok(())
    }

    #[test]
    fn concurrent_pack_refs_between_loose_and_packed_read_never_returns_stale_sha() -> Result<()> {
        let fx = LeakFixture::new("concurrent-pack-hook")?;
        fx.commit_file("a.txt", "one\n")?;
        let v1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let v2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "three\n")?;
        let v3 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &v1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &v2], None)?;

        // Pack refs mid-scan between loose walk and packed-refs read: must keep v2, never stale v1.
        let scanned = read_branch_heads_files_with(&bare, ObjectFormat::Sha1, || {
            drop(run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None));
        })?;
        assert_eq!(scanned.get("feat").map(String::as_str), Some(v2.as_str()));
        assert!(!bare.join("refs/heads/feat").exists());

        // Repeat for batch PR head resolution when a loose override is packed mid-scan.
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &v3], None)?;
        let resolved = resolve_branch_heads_files_with(&bare, ["feat", "main"], ObjectFormat::Sha1, || {
            drop(run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None));
        });
        assert_eq!(resolved.get("feat").map(String::as_str), Some(v3.as_str()));
        assert_eq!(resolved.get("main").map(String::as_str), Some(v3.as_str()));
        Ok(())
    }

    #[test]
    fn reftable_branch_resolution_requires_exact_branch_refs() -> Result<()> {
        let fx = LeakFixture::new("reftable-exact-refs")?;
        fx.commit_file("a.txt", "one\n")?;
        let parent_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let tip_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(parent_sha, tip_sha);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/topic", &tip_sha],
            None,
        )?;
        let _ = run_git(
            &[
                "--git-dir",
                &bare_s,
                "symbolic-ref",
                "refs/heads/alias",
                "refs/heads/topic",
            ],
            None,
        )?;
        let _ = run_git(
            &[
                "--git-dir",
                &bare_s,
                "symbolic-ref",
                "refs/heads/dangling",
                "refs/heads/missing",
            ],
            None,
        )?;
        if run_git(
            &["--git-dir", &bare_s, "refs", "migrate", "--ref-format=reftable"],
            None,
        )
        .is_err()
        {
            return Ok(());
        }
        assert!(uses_non_files_ref_storage(&bare));

        // Exact branches and valid symrefs resolve consistently across single and batch lookups.
        assert_eq!(branch_head_sha(&fx.forge, "demo", "topic")?, tip_sha);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "alias")?, tip_sha);
        let exprs = ["topic~1", "topic^0", "topic^{commit}", "topic@{0}", "*", "dangling"];
        for expr in exprs {
            assert!(
                branch_head_sha(&fx.forge, "demo", expr).is_err(),
                "expected revision expression `{expr}` to be rejected"
            );
        }
        let mut query = vec!["topic", "alias"];
        query.extend_from_slice(&exprs);
        let batch = resolve_branch_heads(&fx.forge, "demo", query)?;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.get("topic").map(String::as_str), Some(tip_sha.as_str()));
        assert_eq!(batch.get("alias").map(String::as_str), Some(tip_sha.as_str()));
        Ok(())
    }

    #[test]
    fn sha1_repo_rejects_64_char_oids_in_loose_and_packed_refs() -> Result<()> {
        let fx = LeakFixture::new("sha1-reject-64")?;
        fx.commit_file("a.txt", "one\n")?;
        let main_sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_eq!(main_sha.len(), 40);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/feat", &main_sha],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;

        let bogus_64 = format!("{:064x}", 1_u8);
        std::fs::write(bare.join("refs/heads/invalid64"), format!("{bogus_64}\n"))?;
        // Corrupt loose override must neither be accepted nor fall back to the packed 40-char SHA.
        std::fs::write(bare.join("refs/heads/feat"), format!("{bogus_64}\n"))?;
        let mut packed = std::fs::read(bare.join("packed-refs"))?;
        packed.extend_from_slice(format!("{bogus_64} refs/heads/packed64\n").as_bytes());
        std::fs::write(bare.join("packed-refs"), packed)?;

        assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, main_sha);
        assert!(branch_head_sha(&fx.forge, "demo", "invalid64").is_err());
        assert!(branch_head_sha(&fx.forge, "demo", "feat").is_err());
        assert!(branch_head_sha(&fx.forge, "demo", "packed64").is_err());

        let batch = resolve_branch_heads(&fx.forge, "demo", ["main", "invalid64", "feat", "packed64"])?;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.get("main").map(String::as_str), Some(main_sha.as_str()));

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.len(), 1);
        assert_eq!(heads.get("main").map(String::as_str), Some(main_sha.as_str()));
        Ok(())
    }

    #[test]
    fn sha256_repo_accepts_64_char_oids_and_rejects_40_char_oids() -> Result<()> {
        let root = unique_temp("sha256-oids");
        let forge = root.join("forge");
        let bare = forge.join("demo.git");
        std::fs::create_dir_all(&forge)?;
        let bare_s = bare.to_string_lossy().into_owned();
        if run_git(&["init", "--bare", "-q", "--object-format=sha256", &bare_s], None).is_err() {
            drop(std::fs::remove_dir_all(&root));
            return Ok(());
        }
        let tree = run_git(&["--git-dir", &bare_s, "hash-object", "-t", "tree", "/dev/null"], None)?;
        let c1 = commit_tree_in_bare(&bare_s, tree.trim(), None, "initial")?;
        assert_eq!(c1.len(), 64);
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/main", &c1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/packed", &c1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/loose", &c1], None)?;

        let bogus_40 = format!("{:040x}", 1_u8);
        std::fs::write(bare.join("refs/heads/bad40"), format!("{bogus_40}\n"))?;
        let mut packed = std::fs::read(bare.join("packed-refs"))?;
        packed.extend_from_slice(format!("{bogus_40} refs/heads/packed40\n").as_bytes());
        std::fs::write(bare.join("packed-refs"), packed)?;

        assert_eq!(branch_head_sha(&forge, "demo", "main")?, c1);
        assert_eq!(branch_head_sha(&forge, "demo", "packed")?, c1);
        assert_eq!(branch_head_sha(&forge, "demo", "loose")?, c1);
        assert!(branch_head_sha(&forge, "demo", "bad40").is_err());
        assert!(branch_head_sha(&forge, "demo", "packed40").is_err());

        let batch = resolve_branch_heads(&forge, "demo", ["main", "packed", "loose", "bad40", "packed40"])?;
        assert_eq!(batch.len(), 3);
        let heads = branch_heads(&forge, "demo")?;
        assert_eq!(heads.len(), 3);
        assert!(!heads.contains_key("bad40"));
        assert!(!heads.contains_key("packed40"));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn repo_object_format_config_validation_rejects_invalid_extensions() -> Result<()> {
        let root = unique_temp("objectformat-config");
        let forge = root.join("forge");
        let bare = forge.join("demo.git");
        std::fs::create_dir_all(bare.join("refs/heads"))?;
        let sha1 = format!("{:040x}", 1_u8);
        std::fs::write(bare.join("refs/heads/main"), format!("{sha1}\n"))?;

        std::fs::write(
            bare.join("config"),
            "[core]\n\trepositoryformatversion = 0\n[extensions]\n\tobjectformat = sha256\n",
        )?;
        assert!(branch_head_sha(&forge, "demo", "main").is_err());

        std::fs::write(
            bare.join("config"),
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = bogus\n",
        )?;
        assert!(branch_head_sha(&forge, "demo", "main").is_err());

        std::fs::write(
            bare.join("config"),
            "[extensions]\n\tobjectformat = sha256\n\tobjectformat = sha1\n[core]\n\trepositoryformatversion = 1\n",
        )?;
        assert_eq!(branch_head_sha(&forge, "demo", "main")?, sha1);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn symref_preserves_unicode_whitespace_in_target_branch_name() -> Result<()> {
        let fx = LeakFixture::new("symref-nbsp")?;
        fx.commit_file("a.txt", "one\n")?;
        let c1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let c2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(c1, c2);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let nbsp_branch = "dev\u{00A0}";
        let nbsp_ref = format!("refs/heads/{nbsp_branch}");
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/dev", &c1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", &nbsp_ref, &c2], None)?;
        let _ = run_git(
            &["--git-dir", &bare_s, "symbolic-ref", "refs/heads/topic", &nbsp_ref],
            None,
        )?;
        let _ = run_git(&["--git-dir", &bare_s, "symbolic-ref", "HEAD", &nbsp_ref], None)?;

        let git_topic = run_git(
            &[
                "--git-dir",
                &bare_s,
                "show-ref",
                "--verify",
                "--hash",
                "refs/heads/topic",
            ],
            None,
        )?
        .trim()
        .to_string();
        assert_eq!(git_topic, c2);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "topic")?, c2);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "dev")?, c1);
        assert_eq!(read_default_branch(&bare), nbsp_branch);
        assert_eq!(read_default_branch_via_git(&bare), nbsp_branch);

        let batch = resolve_branch_heads(&fx.forge, "demo", ["topic", "dev", nbsp_branch])?;
        assert_eq!(batch.get("topic").map(String::as_str), Some(c2.as_str()));
        assert_eq!(batch.get("dev").map(String::as_str), Some(c1.as_str()));
        assert_eq!(batch.get(nbsp_branch).map(String::as_str), Some(c2.as_str()));

        // Pack targets so topic (loose symref) resolves into packed-refs for dev\u{00A0}.
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
        assert_eq!(branch_head_sha(&fx.forge, "demo", "topic")?, c2);
        let packed_batch = resolve_branch_heads(&fx.forge, "demo", ["topic", "dev"])?;
        assert_eq!(packed_batch.get("topic").map(String::as_str), Some(c2.as_str()));
        assert_eq!(packed_batch.get("dev").map(String::as_str), Some(c1.as_str()));

        // Leading ASCII whitespace before `ref:` or OID is invalid in Git and must be rejected.
        std::fs::write(bare.join("refs/heads/lead-sym"), " ref: refs/heads/dev\n")?;
        std::fs::write(bare.join("refs/heads/lead-oid"), format!(" {c1}\n"))?;
        assert!(branch_head_sha(&fx.forge, "demo", "lead-sym").is_err());
        assert!(branch_head_sha(&fx.forge, "demo", "lead-oid").is_err());
        Ok(())
    }

    #[test]
    fn batch_resolve_preserves_loose_heads_when_packed_refs_is_unreadable() -> Result<()> {
        let fx = LeakFixture::new("batch-unreadable-packed")?;
        fx.commit_file("a.txt", "one\n")?;
        let c1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let c2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/feature", &c2], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/other", &c1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "-d", "refs/heads/other"], None)?;
        let packed_path = bare.join("packed-refs");
        drop(std::fs::remove_file(&packed_path));
        std::fs::create_dir(&packed_path)?;

        let batch = resolve_branch_heads(&fx.forge, "demo", ["feature", "other"])?;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.get("feature").map(String::as_str), Some(c2.as_str()));
        assert!(!batch.contains_key("other"));
        assert_eq!(branch_head_sha(&fx.forge, "demo", "feature")?, c2);
        assert!(branch_head_sha(&fx.forge, "demo", "other").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_symbolic_refs_match_git_prefer_symlink_refs() -> Result<()> {
        let fx = LeakFixture::new("prefer-symlink-refs")?;
        fx.commit_file("a.txt", "one\n")?;
        let c1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let c2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "three\n")?;
        let c3 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let git_bare = |args: &[&str]| {
            let mut full = vec!["--git-dir", &bare_s];
            full.extend_from_slice(args);
            run_git(&full, None)
        };
        let _ = git_bare(&["update-ref", "refs/heads/main", &c1])?;
        let _ = git_bare(&["update-ref", "refs/heads/staging", &c2])?;
        // Collision file that OS symlink resolution from refs/heads/topic would mistakenly read.
        let _ = git_bare(&["update-ref", "refs/heads/refs/heads/staging", &c3])?;
        let _ = git_bare(&["config", "core.preferSymlinkRefs", "true"])?;
        let _ = git_bare(&["symbolic-ref", "HEAD", "refs/heads/staging"])?;
        let _ = git_bare(&["symbolic-ref", "refs/heads/topic", "refs/heads/staging"])?;
        assert!(std::fs::symlink_metadata(bare.join("HEAD"))?.file_type().is_symlink());
        assert!(std::fs::symlink_metadata(bare.join("refs/heads/topic"))?
            .file_type()
            .is_symlink());

        // Check both loose+colliding and packed+dangling-OS-symlink states against Git.
        for pack in [false, true] {
            if pack {
                let _ = git_bare(&["update-ref", "-d", "refs/heads/refs/heads/staging"])?;
                let _ = git_bare(&["pack-refs", "--all"])?;
            }
            assert_eq!(read_default_branch_via_git(&bare), "staging");
            assert_eq!(read_default_branch(&bare), "staging");
            assert_eq!(branch_head_sha_via_git(&bare, "demo", "topic", ObjectFormat::Sha1)?, c2);
            assert_eq!(branch_head_sha(&fx.forge, "demo", "topic")?, c2);
            let batch = resolve_branch_heads(&fx.forge, "demo", ["topic"])?;
            assert_eq!(batch.get("topic").map(String::as_str), Some(c2.as_str()));
            let heads = branch_heads(&fx.forge, "demo")?;
            assert_eq!(heads.get("topic").map(String::as_str), Some(c2.as_str()));
            let repos = list_bare_repos(&fx.forge)?;
            assert_eq!(repos.first().map(|r| r.default_branch.as_str()), Some("staging"));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_ref_symlinks_fall_through_to_target_file_like_git() -> Result<()> {
        use std::os::unix::fs::symlink;

        let fx = LeakFixture::new("non-ref-symlinks")?;
        fx.commit_file("a.txt", "one\n")?;
        let c1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let c2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &c1], None)?;

        // Relative non-`refs/` symlink and invalid-refname `refs/` symlink fall through to file reads.
        symlink("staging", bare.join("refs/heads/rel-link"))?;
        std::fs::create_dir_all(bare.join("refs/heads/refs/heads"))?;
        std::fs::write(bare.join("refs/heads/refs/heads/bad..name"), format!("{c2}\n"))?;
        symlink("refs/heads/bad..name", bare.join("refs/heads/bad-ref-link"))?;
        // Directory at OS-relative path must not hide a valid Git symlink symref.
        std::fs::create_dir_all(bare.join("refs/heads/refs/heads/staging"))?;
        symlink("refs/heads/staging", bare.join("refs/heads/dir-shadow"))?;

        for (branch, expected) in [("rel-link", &c1), ("bad-ref-link", &c2), ("dir-shadow", &c1)] {
            assert_eq!(
                branch_head_sha_via_git(&bare, "demo", branch, ObjectFormat::Sha1)?,
                *expected
            );
            assert_eq!(branch_head_sha(&fx.forge, "demo", branch)?, *expected);
        }
        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("rel-link").map(String::as_str), Some(c1.as_str()));
        assert_eq!(heads.get("bad-ref-link").map(String::as_str), Some(c2.as_str()));
        assert_eq!(heads.get("dir-shadow").map(String::as_str), Some(c1.as_str()));
        Ok(())
    }

    #[test]
    fn symref_chain_depth_matches_git_max_depth() -> Result<()> {
        let fx = LeakFixture::new("symref-depth")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/a0", &sha], None)?;
        for i in 1..=6 {
            let src = format!("refs/heads/a{i}");
            let dst = format!("refs/heads/a{}", i - 1);
            let _ = run_git(&["--git-dir", &bare_s, "symbolic-ref", &src, &dst], None)?;
        }

        // Verify both loose target (`a0` loose) and packed target (`a0` in packed-refs).
        for pack in [false, true] {
            if pack {
                let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;
            }
            assert_eq!(branch_head_sha_via_git(&bare, "demo", "a4", ObjectFormat::Sha1)?, sha);
            assert_eq!(branch_head_sha(&fx.forge, "demo", "a4")?, sha);
            assert!(branch_head_sha_via_git(&bare, "demo", "a5", ObjectFormat::Sha1).is_err());
            assert!(branch_head_sha(&fx.forge, "demo", "a5").is_err());
            assert!(branch_head_sha(&fx.forge, "demo", "a6").is_err());

            let batch = resolve_branch_heads(&fx.forge, "demo", ["a4", "a5", "a6"])?;
            assert_eq!(batch.get("a4").map(String::as_str), Some(sha.as_str()));
            assert!(!batch.contains_key("a5") && !batch.contains_key("a6"));

            let heads = branch_heads(&fx.forge, "demo")?;
            assert_eq!(heads.get("a4").map(String::as_str), Some(sha.as_str()));
            assert!(!heads.contains_key("a5") && !heads.contains_key("a6"));
        }
        Ok(())
    }

    #[test]
    fn symbolic_head_chain_depth_matches_git_max_depth() -> Result<()> {
        let fx = LeakFixture::new("head-symref-depth")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/a0", &sha], None)?;
        for i in 1..=4 {
            let _ = run_git(
                &[
                    "--git-dir",
                    &bare_s,
                    "symbolic-ref",
                    &format!("refs/heads/a{i}"),
                    &format!("refs/heads/a{}", i - 1),
                ],
                None,
            )?;
            let _ = run_git(
                &[
                    "--git-dir",
                    &bare_s,
                    "symbolic-ref",
                    &format!("refs/heads/u{i}"),
                    &format!("refs/heads/u{}", i - 1),
                ],
                None,
            )?;
        }

        for (target, expected) in [
            ("refs/heads/a3", "a0"),
            ("refs/heads/a4", "main"),
            ("refs/heads/u3", "u0"),
            ("refs/heads/u4", "main"),
        ] {
            let _ = run_git(&["--git-dir", &bare_s, "symbolic-ref", "HEAD", target], None)?;
            assert_eq!(read_default_branch_via_git(&bare), expected, "git HEAD->{target}");
            assert_eq!(read_default_branch(&bare), expected, "files HEAD->{target}");
        }
        Ok(())
    }

    #[test]
    fn symref_to_non_utf8_packed_target_resolves_across_all_paths() -> Result<()> {
        let fx = LeakFixture::new("symref-non-utf8-target")?;
        fx.commit_file("a.txt", "one\n")?;
        let c1 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        fx.commit_file("a.txt", "two\n")?;
        let c2 = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        assert_ne!(c1, c2);

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &c1], None)?;
        let _ = run_git(&["--git-dir", &bare_s, "pack-refs", "--all"], None)?;

        let mut packed = std::fs::read(bare.join("packed-refs"))?;
        packed.extend_from_slice(c2.as_bytes());
        packed.extend_from_slice(b" refs/heads/zbad\xff\n");
        std::fs::write(bare.join("packed-refs"), packed)?;

        std::fs::write(bare.join("refs/heads/topic"), b"ref: refs/heads/zbad\xff\n")?;
        std::fs::write(bare.join("refs/heads/hop"), b"ref: refs/heads/topic\n")?;

        let git_topic = run_git(
            &["--git-dir", &bare_s, "rev-parse", "--verify", "refs/heads/topic"],
            None,
        )?
        .trim()
        .to_string();
        assert_eq!(git_topic, c2);

        assert_eq!(branch_head_sha(&fx.forge, "demo", "topic")?, c2);
        assert_eq!(branch_head_sha(&fx.forge, "demo", "hop")?, c2);

        let batch = resolve_branch_heads(&fx.forge, "demo", ["topic", "hop", "staging"])?;
        assert_eq!(batch.get("topic").map(String::as_str), Some(c2.as_str()));
        assert_eq!(batch.get("hop").map(String::as_str), Some(c2.as_str()));
        assert_eq!(batch.get("staging").map(String::as_str), Some(c1.as_str()));

        let heads = branch_heads(&fx.forge, "demo")?;
        assert_eq!(heads.get("topic").map(String::as_str), Some(c2.as_str()));
        assert_eq!(heads.get("hop").map(String::as_str), Some(c2.as_str()));
        assert_eq!(heads.get("staging").map(String::as_str), Some(c1.as_str()));

        let repos = list_bare_repos(&fx.forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert!(demo.branches.iter().any(|b| b == "topic"));
        assert!(demo.branches.iter().any(|b| b == "hop"));

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::symlink;

            symlink(
                OsStr::from_bytes(b"refs/heads/zbad\xff"),
                bare.join("refs/heads/symtopic"),
            )?;
            let git_sym = run_git(
                &["--git-dir", &bare_s, "rev-parse", "--verify", "refs/heads/symtopic"],
                None,
            )?
            .trim()
            .to_string();
            assert_eq!(git_sym, c2);
            assert_eq!(branch_head_sha(&fx.forge, "demo", "symtopic")?, c2);
            let sym_batch = resolve_branch_heads(&fx.forge, "demo", ["symtopic"])?;
            assert_eq!(sym_batch.get("symtopic").map(String::as_str), Some(c2.as_str()));
        }
        Ok(())
    }

    fn seed_invalid_branch_refs(bare: &Path, sha: &str) -> Result<Vec<&'static str>> {
        // Invalid loose branch files and invalid parent directories must be rejected just like Git.
        let invalid_loose = [
            ".topic",
            "b.",
            "a..b",
            "a@{b}",
            "a b",
            "a~1",
            "a^1",
            "a:b",
            "a[b",
            ".hidden/sub",
            "dir.lock/sub",
            "bad..dir/sub",
        ];
        for rel in invalid_loose {
            let path = bare.join("refs/heads").join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, format!("{sha}\n"))?;
        }

        // Invalid packed-refs entries and symrefs targeting invalid refnames must also be rejected.
        let invalid_packed = [".packed", "packed.", "packed..dots", "packed.lock", "packed@{0}"];
        let mut packed = String::new();
        for rel in invalid_packed {
            packed.push_str(&format!("{sha} refs/heads/{rel}\n"));
        }
        packed.push_str(&format!("{sha} refs/heads/packed-ok\n"));
        std::fs::write(bare.join("packed-refs"), packed)?;
        std::fs::write(bare.join("refs/heads/to-invalid"), "ref: refs/heads/.packed\n")?;

        Ok(invalid_loose
            .into_iter()
            .chain(invalid_packed)
            .chain(["to-invalid"])
            .collect())
    }

    #[test]
    fn git_refname_validation_rejects_invalid_branch_names_consistently() -> Result<()> {
        let fx = LeakFixture::new("refname-validation")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();
        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();

        // Valid Git branch names that must be accepted, including middle-component trailing dot and `@`.
        let valid_branches = ["valid", "a./b", "@", "build.LOCK"];
        for branch in valid_branches {
            let full = format!("refs/heads/{branch}");
            let _ = run_git(&["--git-dir", &bare_s, "update-ref", &full, &sha], None)?;
        }
        let all_invalid = seed_invalid_branch_refs(&bare, &sha)?;

        let heads = branch_heads(&fx.forge, "demo")?;
        for branch in valid_branches {
            assert_eq!(
                heads.get(branch).map(String::as_str),
                Some(sha.as_str()),
                "valid={branch}"
            );
            assert_eq!(branch_head_sha(&fx.forge, "demo", branch)?, sha, "valid={branch}");
        }
        assert_eq!(heads.get("packed-ok").map(String::as_str), Some(sha.as_str()));

        for branch in &all_invalid {
            assert!(
                !heads.contains_key(*branch),
                "unexpected invalid branch listed: {branch}"
            );
            assert!(
                branch_head_sha(&fx.forge, "demo", branch).is_err(),
                "expected invalid branch `{branch}` to be rejected"
            );
        }
        let batch = resolve_branch_heads(&fx.forge, "demo", all_invalid.iter().copied().chain(["valid"]))?;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.get("valid").map(String::as_str), Some(sha.as_str()));

        // HEAD targeting an invalid refname must fall back to "main", matching Git.
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/.topic\n")?;
        assert_eq!(read_default_branch(&bare), "main");
        Ok(())
    }

    fn assert_repo_format_version_extensions_and_rejections(forge: &Path, bare: &Path, sha: &str) -> Result<()> {
        // Hex/octal version 1 enables extensions.objectformat; version 0x0 rejects it.
        for raw in ["0x1", "01", "+1"] {
            std::fs::write(
                bare.join("config"),
                format!("[core]\n\trepositoryformatversion = {raw}\n[extensions]\n\tobjectformat = sha1\n"),
            )?;
            assert_eq!(branch_head_sha(forge, "demo", "staging")?, sha, "ext raw={raw}");
        }
        std::fs::write(
            bare.join("config"),
            "[core]\n\trepositoryformatversion = 0x0\n[extensions]\n\tobjectformat = sha256\n",
        )?;
        assert!(branch_head_sha(forge, "demo", "staging").is_err());

        // Invalid numeric syntax and unsupported versions > 1 must be rejected, matching Git.
        for bad in ["08", "0x", "0xg", "1x", "2", "0x2", "010", "1k", "", "\"0x0 \""] {
            std::fs::write(
                bare.join("config"),
                format!("[core]\n\trepositoryformatversion = {bad}\n\tbare = true\n"),
            )?;
            assert!(
                branch_head_sha(forge, "demo", "staging").is_err(),
                "expected `{bad}` to be rejected"
            );
        }
        std::fs::write(
            bare.join("config"),
            "[core]\n\trepositoryformatversion\n\tbare = true\n",
        )?;
        assert!(branch_head_sha(forge, "demo", "staging").is_err());
        Ok(())
    }

    #[test]
    fn repository_format_version_parses_git_integer_formats() -> Result<()> {
        let fx = LeakFixture::new("repo-format-version-int")?;
        fx.commit_file("a.txt", "one\n")?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&fx.work))?.trim().to_string();

        let bare = fx.forge.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &sha], None)?;
        let _ = run_git(
            &["--git-dir", &bare_s, "symbolic-ref", "HEAD", "refs/heads/staging"],
            None,
        )?;

        for raw in [
            "0",
            "0x0",
            "0X0",
            "0x1",
            "00",
            "01",
            "+0",
            "+1",
            "-1",
            "0k",
            "0x0k",
            "\"0x0\"",
            "0\"x\"0",
            "0x0 # inline comment",
        ] {
            std::fs::write(
                bare.join("config"),
                format!("[core]\n\trepositoryformatversion = {raw}\n\tbare = true\n"),
            )?;
            let git_head = run_git(&["--git-dir", &bare_s, "symbolic-ref", "--short", "HEAD"], None)?
                .trim()
                .to_string();
            assert_eq!(git_head, "staging", "git raw={raw}");
            assert_eq!(read_default_branch(&bare), "staging", "raw={raw}");
            assert_eq!(branch_head_sha(&fx.forge, "demo", "staging")?, sha, "raw={raw}");
            let repos = list_bare_repos(&fx.forge)?;
            let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
            assert_eq!(demo.default_branch, "staging", "list_bare_repos raw={raw}");
            assert!(
                demo.branches.iter().any(|b| b == "staging"),
                "expected staging branch for raw={raw}"
            );
        }

        assert_repo_format_version_extensions_and_rejections(&fx.forge, &bare, &sha)
    }

    #[test]
    fn parse_repo_config_strips_single_leading_utf8_bom() -> Result<()> {
        let parsed = parse_repo_config_bytes(
            b"\xEF\xBB\xBF[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n",
        );
        assert_eq!(parsed.object_format()?, ObjectFormat::Sha256);

        let parsed_ext_first = parse_repo_config_bytes(
            b"\xEF\xBB\xBF[extensions]\n\tobjectformat = sha256\n[core]\n\trepositoryformatversion = 1\n",
        );
        assert_eq!(parsed_ext_first.object_format()?, ObjectFormat::Sha256);

        // A second BOM is rejected by Git, so stripping only one leading BOM preserves parity.
        let double_bom = parse_repo_config_bytes(
            b"\xEF\xBB\xBF\xEF\xBB\xBF[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n",
        );
        assert!(double_bom.object_format().is_err());
        Ok(())
    }

    fn commit_tree_in_bare(bare_s: &str, tree: &str, parent: Option<&str>, message: &str) -> Result<String> {
        let mut args = vec![
            "--git-dir",
            bare_s,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@local",
            "commit-tree",
            tree,
        ];
        if let Some(p) = parent {
            args.extend(["-p", p]);
        }
        args.extend(["-m", message]);
        Ok(run_git(&args, None)?.trim().to_string())
    }

    fn seed_sha256_repo_with_config(
        bare: &Path,
        transform: impl FnOnce(Vec<u8>) -> Vec<u8>,
    ) -> Result<(String, String)> {
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(
            &["init", "--bare", "--object-format=sha256", "-b", "staging", &bare_s],
            None,
        )?;
        let config = transform(std::fs::read(bare.join("config"))?);
        std::fs::write(bare.join("config"), config)?;

        let tree = String::from_utf8(run_git_bytes(&["--git-dir", &bare_s, "mktree"], None, &[])?)?
            .trim()
            .to_string();
        let staging_sha = commit_tree_in_bare(&bare_s, &tree, None, "init")?;
        let topic_sha = commit_tree_in_bare(&bare_s, &tree, Some(&staging_sha), "topic")?;
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/staging", &staging_sha],
            None,
        )?;
        let _ = run_git(
            &["--git-dir", &bare_s, "update-ref", "refs/heads/topic", &topic_sha],
            None,
        )?;
        Ok((staging_sha, topic_sha))
    }

    fn assert_sha256_repo_reads(
        forge: &Path,
        bare: &Path,
        name: &str,
        staging_sha: &str,
        topic_sha: &str,
    ) -> Result<()> {
        assert_eq!((staging_sha.len(), topic_sha.len()), (64, 64));
        let git_head = run_git(
            &["--git-dir", &bare.to_string_lossy(), "symbolic-ref", "--short", "HEAD"],
            None,
        )?
        .trim()
        .to_string();
        assert_eq!(git_head, "staging");

        assert_eq!(read_default_branch(bare), "staging");
        assert_eq!(branch_head_sha(forge, name, "staging")?, staging_sha);
        assert_eq!(branch_head_sha(forge, name, "topic")?, topic_sha);

        let heads = branch_heads(forge, name)?;
        assert_eq!(heads.get("staging").map(String::as_str), Some(staging_sha));
        assert_eq!(heads.get("topic").map(String::as_str), Some(topic_sha));

        let repos = list_bare_repos(forge)?;
        let repo = repos.first().ok_or_else(|| anyhow!("expected {name} repo"))?;
        assert_eq!(repo.default_branch, "staging");
        assert_eq!(repo.default_ref, "refs/heads/staging");
        assert_eq!(repo.branches, vec!["staging", "topic"]);
        Ok(())
    }

    #[test]
    fn sha256_repo_with_utf8_bom_config_lists_and_resolves_branches() -> Result<()> {
        let root = unique_temp("sha256-bom");
        let forge = root.join("forge");
        std::fs::create_dir_all(&forge)?;
        let bare = forge.join("bom.git");
        let (staging_sha, topic_sha) = seed_sha256_repo_with_config(&bare, |orig| {
            let mut out = vec![0xEF, 0xBB, 0xBF];
            out.extend_from_slice(&orig);
            out
        })?;
        assert_sha256_repo_reads(&forge, &bare, "bom", &staging_sha, &topic_sha)?;
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn parse_repo_config_handles_multiline_continuations() -> Result<()> {
        let cases: &[(&[u8], ObjectFormat, bool)] = &[
            (
                b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha\\\n256\n",
                ObjectFormat::Sha256,
                false,
            ),
            (
                b"[core]\n\trepositoryformatversion = \\\n\t0x\\\n1\n[extensions]\n\tobjectformat = \\\n\t  sha256\n",
                ObjectFormat::Sha256,
                false,
            ),
            (
                b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = \"sha\\\n256\" # comment\n",
                ObjectFormat::Sha256,
                false,
            ),
            (
                b"[core]\r\n\trepositoryformatversion = 1\r\n[extensions]\r\n\tobjectformat = sha\\\r\n256\r\n\trefstorage = ref\\\r\ntable\r\n",
                ObjectFormat::Sha256,
                true,
            ),
            (
                b"# comment ending with \\\n[core]\n\tbare = true # inline \\\n\trepositoryformatversion = 1\n[extensions]\n\tother = foo\\\\\n\tobjectformat = sha256\n",
                ObjectFormat::Sha256,
                false,
            ),
            // A continuation in another section consumes `[extensions]` as part of that value.
            (
                b"[core]\n\trepositoryformatversion = 1\n\tother = foo\\\n[extensions]\n\tobjectformat = sha256\n",
                ObjectFormat::Sha1,
                false,
            ),
        ];
        for (raw, expected_fmt, expected_non_files) in cases {
            let parsed = parse_repo_config_bytes(raw);
            assert_eq!(parsed.object_format()?, *expected_fmt);
            assert_eq!(parsed.uses_non_files_refstorage(), *expected_non_files);
        }

        // Invalid escape (`\ `) and unclosed quote spanning a newline are rejected.
        for bad in [
            &b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha\\ \n256\n"[..],
            &b"[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = \"sha\n256\"\n"[..],
        ] {
            assert!(parse_repo_config_bytes(bad).object_format().is_err());
        }
        Ok(())
    }

    #[test]
    fn sha256_repo_with_multiline_config_lists_and_resolves_branches() -> Result<()> {
        let root = unique_temp("sha256-multiline");
        let forge = root.join("forge");
        std::fs::create_dir_all(&forge)?;
        let bare = forge.join("multiline.git");
        let (staging_sha, topic_sha) = seed_sha256_repo_with_config(&bare, |orig| {
            String::from_utf8_lossy(&orig)
                .replace("repositoryformatversion = 1", "repositoryformatversion = \\\n\t1")
                .replace("objectformat = sha256", "objectformat = sha\\\n256")
                .into_bytes()
        })?;
        assert_sha256_repo_reads(&forge, &bare, "multiline", &staging_sha, &topic_sha)?;
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn ambiguous_default_ref_preserves_unambiguous_short_name_across_backends() -> Result<()> {
        let fx = LeakFixture::new("ambiguous-default-ref")?;
        let (tag, branch) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();
        let cases = [
            ("refs/heads/release", "heads/release", branch.as_str()),
            ("refs/tags/release", "tags/release", tag.as_str()),
            ("refs/custom/release", "custom/release", tag.as_str()),
            ("refs/heads/config", "config", branch.as_str()),
            ("refs/heads/HEAD", "heads/HEAD", branch.as_str()),
        ];
        for (refname, _, sha) in cases {
            let _ = fx.git_bare(&["update-ref", refname, sha])?;
        }
        for (target, short, sha) in cases {
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", target])?;
            assert_eq!(read_default_branch(&bare), short, "files HEAD->{target}");
            assert_eq!(read_default_branch_via_git(&bare), short, "git HEAD->{target}");
            let demo = fx.demo_repo()?;
            assert_eq!(demo.default_branch, short, "list_bare_repos HEAD->{target}");
            assert_eq!(demo.default_ref, target);
            assert_eq!(fx.resolve_commit(short)?, sha, "round-trip rev-parse {short}");
        }

        // Packed colliding tag, unborn branch, and doubly ambiguous refs must agree across backends.
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/release"])?;
        let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
        assert_eq!(read_default_branch(&bare), "heads/release");
        assert_eq!(read_default_branch_via_git(&bare), "heads/release");

        let edge_cases = [
            ("refs/tags/unborn", tag.as_str(), "refs/heads/unborn", "heads/unborn"),
            (
                "refs/heads/heads/release",
                tag.as_str(),
                "refs/heads/release",
                "refs/heads/release",
            ),
            (
                "refs/heads/custom/release",
                branch.as_str(),
                "refs/custom/release",
                "refs/custom/release",
            ),
        ];
        for (extra_ref, extra_sha, head_target, expected) in edge_cases {
            let _ = fx.git_bare(&["update-ref", extra_ref, extra_sha])?;
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", head_target])?;
            assert_eq!(read_default_branch(&bare), expected, "files {head_target}");
            assert_eq!(read_default_branch_via_git(&bare), expected, "git {head_target}");
        }
        Ok(())
    }

    #[test]
    fn branch_listings_preserve_unambiguous_names_and_round_trip() -> Result<()> {
        let fx = LeakFixture::new("unambig-branch-listings")?;
        let (tag_sha, branch_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        // Divergent tag `main`, divergent non-default branch/tag `release`, and remote collision `topic`.
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/main"])?;
        for (refname, sha) in [
            ("refs/heads/main", branch_sha.as_str()),
            ("refs/tags/main", tag_sha.as_str()),
            ("refs/heads/release", branch_sha.as_str()),
            ("refs/tags/release", tag_sha.as_str()),
            ("refs/heads/topic", branch_sha.as_str()),
            ("refs/remotes/topic/HEAD", tag_sha.as_str()),
            ("refs/heads/clean", branch_sha.as_str()),
        ] {
            let _ = fx.git_bare(&["update-ref", refname, sha])?;
        }

        for packed in [false, true] {
            if packed {
                let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
            }
            let demo = fx.demo_repo()?;
            assert_eq!(demo.default_branch, "heads/main", "packed={packed}");
            assert_eq!(
                demo.branches,
                vec!["clean", "heads/main", "heads/release", "heads/topic"],
                "files branches packed={packed}"
            );
            assert_eq!(
                list_branch_names_via_git(&bare, ObjectFormat::Sha1)?,
                demo.branches,
                "git branches parity packed={packed}"
            );
            for name in &demo.branches {
                assert_eq!(
                    fx.resolve_commit(name)?,
                    branch_sha,
                    "round-trip listed branch `{name}` packed={packed}"
                );
            }
        }

        // Doubly ambiguous `refs/heads/main` (with `refs/heads/heads/main`) falls back to full ref.
        let _ = fx.git_bare(&["update-ref", "refs/heads/heads/main", &tag_sha])?;
        let demo = fx.demo_repo()?;
        assert_eq!(demo.default_branch, "refs/heads/main");
        assert!(demo.branches.iter().any(|b| b == "refs/heads/main"));
        assert!(!demo.branches.iter().any(|b| b == "main"));
        assert_eq!(
            list_branch_names_via_git(&bare, ObjectFormat::Sha1)?,
            demo.branches,
            "doubly ambiguous parity"
        );
        Ok(())
    }

    #[test]
    fn sha_shaped_and_reserved_branches_qualify_across_backends() -> Result<()> {
        let fx = LeakFixture::new("sha-shaped-branches")?;
        let (old_sha, new_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        let missing_hex = "deadbeef".repeat(5);
        let upper_hex = "CAFEBABE".repeat(5);
        let cases = [
            (old_sha.as_str(), format!("heads/{old_sha}")),
            (missing_hex.as_str(), format!("heads/{missing_hex}")),
            (upper_hex.as_str(), format!("heads/{upper_hex}")),
            ("@", "heads/@".to_string()),
            ("-dash", "heads/-dash".to_string()),
        ];

        for (branch, expected) in &cases {
            let full_ref = format!("refs/heads/{branch}");
            let _ = fx.git_bare(&["update-ref", &full_ref, &new_sha])?;
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", &full_ref])?;

            assert_eq!(read_default_branch(&bare), *expected, "files HEAD->{full_ref}");
            assert_eq!(read_default_branch_via_git(&bare), *expected, "git HEAD->{full_ref}");

            let demo = fx.demo_repo()?;
            assert_eq!(demo.default_branch, *expected);
            assert!(
                demo.branches.contains(expected),
                "missing {expected} in {:?}",
                demo.branches
            );
            assert_eq!(list_branch_names_via_git(&bare, ObjectFormat::Sha1)?, demo.branches);
            assert_eq!(fx.resolve_commit(expected)?, new_sha, "round-trip {expected}");
        }

        // Colliding `refs/heads/heads/<old_sha>` forces the full refname `refs/heads/<old_sha>`.
        let full_old = format!("refs/heads/{old_sha}");
        let _ = fx.git_bare(&["update-ref", &format!("refs/heads/heads/{old_sha}"), &old_sha])?;
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", &full_old])?;
        assert_eq!(read_default_branch(&bare), full_old);
        assert_eq!(read_default_branch_via_git(&bare), full_old);
        let demo = fx.demo_repo()?;
        assert_eq!(demo.default_branch, full_old);
        assert!(demo.branches.contains(&full_old));
        assert_eq!(list_branch_names_via_git(&bare, ObjectFormat::Sha1)?, demo.branches);
        Ok(())
    }

    #[test]
    fn sha256_repo_qualifies_64_hex_branch_but_keeps_40_hex_branch() -> Result<()> {
        let root = unique_temp("sha256-branch-name");
        let forge = root.join("forge");
        std::fs::create_dir_all(&forge)?;
        let bare = forge.join("demo.git");
        let (old_sha, new_sha) = seed_sha256_repo_with_config(&bare, |orig| orig)?;

        let bare_s = bare.to_string_lossy().into_owned();
        let forty_hex = "a".repeat(40);
        let full_64 = format!("refs/heads/{old_sha}");
        let full_40 = format!("refs/heads/{forty_hex}");
        for args in [
            &[
                "--git-dir",
                bare_s.as_str(),
                "update-ref",
                full_64.as_str(),
                new_sha.as_str(),
            ][..],
            &[
                "--git-dir",
                bare_s.as_str(),
                "update-ref",
                full_40.as_str(),
                new_sha.as_str(),
            ],
            &["--git-dir", bare_s.as_str(), "symbolic-ref", "HEAD", full_64.as_str()],
        ] {
            let _ = run_git(args, None)?;
        }

        let expected_64 = format!("heads/{old_sha}");
        assert_eq!(read_default_branch(&bare), expected_64);
        assert_eq!(read_default_branch_via_git(&bare), expected_64);
        let repos = list_bare_repos(&forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, expected_64);
        assert!(demo.branches.contains(&expected_64));
        assert!(demo.branches.contains(&forty_hex));
        assert_eq!(list_branch_names_via_git(&bare, ObjectFormat::Sha256)?, demo.branches);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn remote_default_refs_advertise_router_accepted_qualified_names() -> Result<()> {
        let fx = LeakFixture::new("remote-default-ref")?;
        let (other_sha, topic_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        let cases = [
            ("refs/remotes/origin/topic", "remotes/origin/topic"),
            ("refs/remotes/origin/HEAD", "remotes/origin/HEAD"),
            ("refs/remotes/remotes/topic", "remotes/remotes/topic"),
        ];
        for (full_ref, expected) in cases {
            let _ = fx.git_bare(&["update-ref", full_ref, &topic_sha])?;
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", full_ref])?;
            assert_eq!(read_default_branch(&bare), expected, "files {full_ref}");
            assert_eq!(read_default_branch_via_git(&bare), expected, "git {full_ref}");
            let demo = fx.demo_repo()?;
            assert_eq!(demo.default_branch, expected, "list_bare_repos {full_ref}");
            assert_eq!(fx.resolve_commit(expected)?, topic_sha);
        }

        // Exact collision (`refs/heads/remotes/origin/topic`) and prefix shadow (`refs/heads/remotes`)
        // both promote the advertised name to the full refname across backends.
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/remotes/origin/topic"])?;
        let _ = fx.git_bare(&["update-ref", "refs/heads/remotes/origin/topic", &other_sha])?;
        assert_eq!(read_default_branch(&bare), "refs/remotes/origin/topic");
        assert_eq!(read_default_branch_via_git(&bare), "refs/remotes/origin/topic");

        let _ = fx.git_bare(&["update-ref", "-d", "refs/heads/remotes/origin/topic"])?;
        let _ = fx.git_bare(&["update-ref", "refs/heads/remotes", &other_sha])?;
        for packed in [false, true] {
            if packed {
                let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
            }
            assert_eq!(
                read_default_branch(&bare),
                "refs/remotes/origin/topic",
                "files packed={packed}"
            );
            assert_eq!(
                read_default_branch_via_git(&bare),
                "refs/remotes/origin/topic",
                "git packed={packed}"
            );
            assert_eq!(fx.demo_repo()?.default_branch, "refs/remotes/origin/topic");
        }
        Ok(())
    }

    #[test]
    fn primary_branch_prefix_shadows_promote_qualified_refs_to_full_refname() -> Result<()> {
        let fx = LeakFixture::new("primary-prefix-shadow")?;
        let (other_sha, target_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        for (refname, sha) in [
            ("refs/heads/heads", other_sha.as_str()),
            ("refs/heads/release", target_sha.as_str()),
            ("refs/tags/release", other_sha.as_str()),
            ("refs/heads/custom", other_sha.as_str()),
            ("refs/custom/topic", target_sha.as_str()),
        ] {
            let _ = fx.git_bare(&["update-ref", refname, sha])?;
        }

        for (target, expected) in [
            ("refs/heads/release", "refs/heads/release"),
            ("refs/custom/topic", "refs/custom/topic"),
        ] {
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", target])?;
            assert_eq!(read_default_branch(&bare), expected, "files {target}");
            assert_eq!(read_default_branch_via_git(&bare), expected, "git {target}");
            assert_eq!(fx.demo_repo()?.default_branch, expected);
        }

        let demo = fx.demo_repo()?;
        assert!(demo.branches.iter().any(|b| b == "refs/heads/release"));
        assert!(!demo.branches.iter().any(|b| b == "heads/release"));
        assert_eq!(list_branch_names_via_git(&bare, ObjectFormat::Sha1)?, demo.branches);
        Ok(())
    }

    #[test]
    fn sha_prefixed_and_nested_refs_custom_refs_advertise_full_refname() -> Result<()> {
        let fx = LeakFixture::new("sha-and-nested-custom-refs")?;
        let (other_sha, target_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();
        let short_sha = other_sha.get(..7).ok_or_else(|| anyhow!("short sha"))?;

        let full_sha_ref = format!("refs/{other_sha}/src");
        let short_sha_ref = format!("refs/{short_sha}/src");
        let nested_refs_ref = "refs/refs/heads/main/topic";
        for refname in [full_sha_ref.as_str(), short_sha_ref.as_str(), nested_refs_ref] {
            let _ = fx.git_bare(&["update-ref", refname, &target_sha])?;
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", refname])?;
            for packed in [false, true] {
                if packed {
                    let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
                }
                assert_eq!(read_default_branch(&bare), refname, "files {refname} packed={packed}");
                assert_eq!(
                    read_default_branch_via_git(&bare),
                    refname,
                    "git {refname} packed={packed}"
                );
                assert_eq!(fx.demo_repo()?.default_branch, refname);
                assert_eq!(fx.resolve_commit(refname)?, target_sha);
            }
        }
        Ok(())
    }

    #[test]
    fn descendant_collisions_promote_short_refs_across_backends() -> Result<()> {
        let fx = LeakFixture::new("descendant-ref-shortening")?;
        let (other_sha, target_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        for (refname, sha) in [
            ("refs/heads/release", target_sha.as_str()),
            ("refs/tags/release", other_sha.as_str()),
            ("refs/heads/heads/release/src", other_sha.as_str()),
            ("refs/heads/refs/heads/release/src", other_sha.as_str()),
            ("refs/remotes/origin/topic", target_sha.as_str()),
            ("refs/heads/remotes/origin/topic/src", other_sha.as_str()),
        ] {
            let _ = fx.git_bare(&["update-ref", refname, sha])?;
        }

        for packed in [false, true] {
            if packed {
                let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
            }
            for (head_target, expected) in [
                ("refs/heads/release", "refs/heads/release"),
                ("refs/remotes/origin/topic", "refs/remotes/origin/topic"),
                ("refs/heads/refs/heads/release/src", "heads/refs/heads/release/src"),
            ] {
                let _ = fx.git_bare(&["symbolic-ref", "HEAD", head_target])?;
                assert_eq!(
                    read_default_branch(&bare),
                    expected,
                    "files {head_target} packed={packed}"
                );
                assert_eq!(
                    read_default_branch_via_git(&bare),
                    expected,
                    "git {head_target} packed={packed}"
                );
            }
            let demo = fx.demo_repo()?;
            assert!(demo.branches.iter().any(|b| b == "refs/heads/release"));
            assert!(!demo.branches.iter().any(|b| b == "heads/release"));
            assert!(demo.branches.iter().any(|b| b == "heads/refs/heads/release/src"));
            assert_eq!(
                list_branch_names_via_git(&bare, ObjectFormat::Sha1)?,
                demo.branches,
                "branch parity packed={packed}"
            );
        }

        // Empty namespace dir under `refs/tags/clean/` must not trigger a false-positive collision,
        // whereas a real descendant tag `refs/tags/clean/src` promotes `clean` to `heads/clean`.
        let _ = fx.git_bare(&["update-ref", "refs/heads/clean", &target_sha])?;
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/clean"])?;
        std::fs::create_dir_all(bare.join("refs/tags/clean"))?;
        assert_eq!(read_default_branch(&bare), "clean");
        assert_eq!(read_default_branch_via_git(&bare), "clean");

        let _ = fx.git_bare(&["update-ref", "refs/tags/clean/src", &other_sha])?;
        assert_eq!(read_default_branch(&bare), "heads/clean");
        assert_eq!(read_default_branch_via_git(&bare), "heads/clean");
        let demo = fx.demo_repo()?;
        assert!(demo.branches.iter().any(|b| b == "heads/clean"));
        assert!(!demo.branches.iter().any(|b| b == "clean"));
        assert_eq!(list_branch_names_via_git(&bare, ObjectFormat::Sha1)?, demo.branches);
        Ok(())
    }

    #[test]
    fn bounded_loose_ref_reads_handle_oversized_collision_candidates() -> Result<()> {
        use std::io::Write;

        let fx = LeakFixture::new("oversized-loose-ref-probe")?;
        let (other_sha, target_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();
        let oversized_len = 32 * 1024 * 1024_u64;

        let _ = fx.git_bare(&["update-ref", "refs/heads/logs/HEAD", &target_sha])?;
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/logs/HEAD"])?;
        std::fs::create_dir_all(bare.join("logs"))?;
        let reflog_path = bare.join("logs/HEAD");

        // 1. Oversized 32 MiB zero-filled file at `logs/HEAD`: rejected as invalid without reading
        //    the whole file, leaving branch `logs/HEAD` unambiguous.
        let zero_file = std::fs::File::create(&reflog_path)?;
        zero_file.set_len(oversized_len)?;
        drop(zero_file);
        assert!(matches!(
            read_loose_ref_file(&reflog_path, ObjectFormat::Sha1),
            LooseRef::Invalid
        ));
        let demo = fx.demo_repo()?;
        assert_eq!(demo.default_branch, "logs/HEAD");
        assert!(demo.branches.iter().any(|b| b == "logs/HEAD"));

        // 2. Oversized 32 MiB `ref:`-prefixed file: capped at MAX_LOOSE_REF_BYTES and rejected.
        let mut big_sym = std::fs::File::create(&reflog_path)?;
        big_sym.write_all(b"ref: refs/heads/main\n")?;
        big_sym.set_len(oversized_len)?;
        drop(big_sym);
        assert!(matches!(
            read_loose_ref_file(&reflog_path, ObjectFormat::Sha1),
            LooseRef::Invalid
        ));
        assert_eq!(fx.demo_repo()?.default_branch, "logs/HEAD");

        // 3. Oversized 32 MiB real Git reflog (`<oid> <oid> ...`): recognized from the bounded
        //    128-byte head chunk just like Git's `parse_loose_ref_contents`, qualifying the branch
        //    so `rev-parse` cannot resolve the reflog instead of the branch.
        let mut real_reflog = std::fs::File::create(&reflog_path)?;
        writeln!(
            real_reflog,
            "{other_sha} {target_sha} Test <t@test> 0 +0000\tcommit: two"
        )?;
        real_reflog.set_len(oversized_len)?;
        drop(real_reflog);
        assert!(matches!(
            read_loose_ref_file(&reflog_path, ObjectFormat::Sha1),
            LooseRef::Oid(ref oid) if oid == &other_sha
        ));
        let demo = fx.demo_repo()?;
        assert_eq!(demo.default_branch, "heads/logs/HEAD");
        assert!(demo.branches.iter().any(|b| b == "heads/logs/HEAD"));
        assert_eq!(fx.resolve_commit(&demo.default_branch)?, target_sha);

        // 4. Oversized corrupt loose branch file suppresses stale packed-refs without full read.
        let _ = fx.git_bare(&["update-ref", "refs/heads/oversized-bad", &other_sha])?;
        let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
        let bad_loose = bare.join("refs/heads/oversized-bad");
        let bad_file = std::fs::File::create(&bad_loose)?;
        bad_file.set_len(oversized_len)?;
        drop(bad_file);
        assert!(branch_head_sha(&fx.forge, "demo", "oversized-bad").is_err());
        assert!(!fx.demo_repo()?.branches.iter().any(|b| b == "oversized-bad"));
        Ok(())
    }

    #[test]
    fn branch_named_refs_is_qualified_across_files_and_reftable_backends() -> Result<()> {
        let fx = LeakFixture::new("branch-named-refs")?;
        let (refs_sha, main_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        let _ = fx.git_bare(&["update-ref", "refs/heads/refs", &refs_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/tags/refs", &refs_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/refs", &refs_sha])?;

        // Check files (loose & packed), then migrate to reftable and re-verify.
        for mode in ["loose", "packed", "reftable"] {
            if mode == "packed" {
                let _ = fx.git_bare(&["pack-refs", "--all", "--prune"])?;
            } else if mode == "reftable" {
                if fx.git_bare(&["refs", "migrate", "--ref-format=reftable"]).is_err() {
                    break;
                }
                assert!(uses_non_files_ref_storage(&bare));
            }

            // Without a `heads`/`tags` branch or tag, `refs/heads/refs` qualifies to `heads/refs`,
            // `refs/tags/refs` qualifies to `tags/refs`, and `refs/refs` stays `refs/refs`.
            for (head_target, expected) in [
                ("refs/heads/refs", "heads/refs"),
                ("refs/tags/refs", "tags/refs"),
                ("refs/refs", "refs/refs"),
            ] {
                let _ = fx.git_bare(&["symbolic-ref", "HEAD", head_target])?;
                assert_eq!(read_default_branch(&bare), expected, "{mode} files {head_target}");
                assert_eq!(read_default_branch_via_git(&bare), expected, "{mode} git {head_target}");
                let demo = fx.demo_repo()?;
                assert_eq!(demo.default_branch, expected, "{mode} list {head_target}");
                assert!(demo.branches.iter().any(|b| b == "heads/refs"), "{mode}");
                assert!(!demo.branches.iter().any(|b| b == "refs"), "{mode}");
                assert_eq!(fx.resolve_commit(&demo.default_branch)?, refs_sha, "{mode}");
            }
            assert_eq!(branch_head_sha(&fx.forge, "demo", "refs")?, refs_sha);
            assert_eq!(branch_head_sha(&fx.forge, "demo", "main")?, main_sha);
            assert_eq!(
                list_branch_names_via_git(&bare, ObjectFormat::Sha1)?,
                fx.demo_repo()?.branches,
                "{mode} branch parity"
            );

            // Adding branch `heads` shadows `heads/refs`, promoting `refs/heads/refs` to canonical.
            let _ = fx.git_bare(&["update-ref", "refs/heads/heads", &main_sha])?;
            let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/refs"])?;
            assert_eq!(read_default_branch(&bare), "refs/heads/refs", "{mode} shadowed");
            assert_eq!(
                read_default_branch_via_git(&bare),
                "refs/heads/refs",
                "{mode} git shadowed"
            );
            let demo = fx.demo_repo()?;
            assert_eq!(demo.default_branch, "refs/heads/refs", "{mode} list shadowed");
            assert!(demo.branches.iter().any(|b| b == "refs/heads/refs"), "{mode}");
            assert!(!demo.branches.iter().any(|b| b == "heads/refs"), "{mode}");
            let _ = fx.git_bare(&["update-ref", "-d", "refs/heads/heads"])?;
        }
        Ok(())
    }

    #[test]
    fn reftable_listing_uses_constant_git_processes_without_per_branch_show_ref() -> Result<()> {
        let fx = LeakFixture::new("reftable-process-count")?;
        let (other_sha, target_sha) = fx.seed_two_commits()?;
        let bare = fx.bare_dir();

        if fx.git_bare(&["refs", "migrate", "--ref-format=reftable"]).is_err() {
            // Host git predates `git refs migrate --ref-format=reftable` (Git < 2.45).
            return Ok(());
        }
        assert!(uses_non_files_ref_storage(&bare));

        // Add branches that collide with tags, remotes, root refs, and canonical `refs/*`.
        for i in 1..=6 {
            let _ = fx.git_bare(&["update-ref", &format!("refs/heads/topic{i}"), &target_sha])?;
            let _ = fx.git_bare(&["update-ref", &format!("refs/tags/topic{i}"), &other_sha])?;
        }
        let _ = fx.git_bare(&["update-ref", "refs/heads/remcol", &target_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/remotes/remcol", &other_sha])?;
        let _ = fx.git_bare(&["update-ref", "ORIG_HEAD", &other_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/heads/ORIG_HEAD", &target_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/heads/HEAD", &target_sha])?;
        let _ = fx.git_bare(&["update-ref", "refs/heads/refs", &target_sha])?;
        let _ = fx.git_bare(&["symbolic-ref", "HEAD", "refs/heads/topic1"])?;

        let (repos_res, list_calls) = record_git_calls(|| list_bare_repos(&fx.forge));
        let repos = repos_res?;
        let demo = repos
            .into_iter()
            .find(|r| r.name == "demo")
            .ok_or_else(|| anyhow!("missing demo repo"))?;

        // Listing a reftable repo must stay O(1): 1 `symbolic-ref` + 1 `for-each-ref`, 0 `show-ref`.
        assert_eq!(
            list_calls.len(),
            2,
            "expected constant 2 git calls for reftable listing, got {list_calls:?}"
        );
        assert!(
            !list_calls.iter().any(|args| args.iter().any(|arg| arg == "show-ref")),
            "reftable listing must not spawn show-ref subprocesses: {list_calls:?}"
        );

        assert_eq!(demo.default_branch, "heads/topic1");
        for i in 1..=6 {
            assert!(demo.branches.iter().any(|b| b == &format!("heads/topic{i}")));
            assert!(!demo.branches.iter().any(|b| b == &format!("topic{i}")));
        }
        assert!(demo.branches.iter().any(|b| b == "heads/remcol"));
        assert!(demo.branches.iter().any(|b| b == "heads/ORIG_HEAD"));
        assert!(demo.branches.iter().any(|b| b == "heads/HEAD"));
        assert!(demo.branches.iter().any(|b| b == "heads/refs"));
        assert!(!demo.branches.iter().any(|b| b == "refs"));

        // `shorten_ref_in_bare` on an existing reftable ref must also avoid `show-ref`.
        let (shortened, shorten_calls) = record_git_calls(|| shorten_ref_in_bare(&bare, "refs/heads/ORIG_HEAD"));
        assert_eq!(shortened, "heads/ORIG_HEAD");
        assert_eq!(
            shorten_calls.len(),
            1,
            "expected single for-each-ref call, got {shorten_calls:?}"
        );
        assert!(
            !shorten_calls
                .iter()
                .any(|args| args.iter().any(|arg| arg == "show-ref")),
            "shorten_ref_in_bare must not spawn show-ref for existing refs: {shorten_calls:?}"
        );

        Ok(())
    }

    #[test]
    fn test_git_subprocesses_do_not_inherit_host_identity() -> Result<()> {
        let root = unique_temp("no-host-identity");
        let bare = root.join("demo.git");
        let bare_s = bare.to_string_lossy().into_owned();
        let _ = run_git(&["init", "--bare", "-q", "-b", "staging", &bare_s], None)?;
        let tree = String::from_utf8(run_git_bytes(&["--git-dir", &bare_s, "mktree"], None, &[])?)?
            .trim()
            .to_string();
        let err = run_git(&["--git-dir", &bare_s, "commit-tree", &tree, "-m", "no-ident"], None);
        drop(std::fs::remove_dir_all(&root));
        assert!(
            err.is_err(),
            "commit-tree without explicit identity must fail in tests instead of inheriting host config or GECOS"
        );
        Ok(())
    }
}
