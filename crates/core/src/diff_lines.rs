use crate::model::LineAnchor;

pub(crate) fn diff_shows(diff: &str, anchor: &LineAnchor) -> bool {
    let want_old = anchor.side == "old";
    let mut lines = diff.lines();
    let mut paths: (Option<String>, Option<String>) = (None, None);
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") {
            paths = (None, None);
        } else if let Some(p) = line.strip_prefix("--- ") {
            paths.0 = side_path(p, "a/");
        } else if let Some(p) = line.strip_prefix("+++ ") {
            paths.1 = side_path(p, "b/");
        } else if let Some((mut old_no, mut old_left, mut new_no, mut new_left)) = hunk_header(line) {
            let in_file = [&paths.0, &paths.1]
                .iter()
                .any(|p| p.as_deref() == Some(anchor.file_path.as_str()));
            while old_left > 0 || new_left > 0 {
                let Some(body) = lines.next() else { break };
                let (on_old, on_new) = match body.as_bytes().first() {
                    Some(b'-') => (true, false),
                    Some(b'+') => (false, true),
                    Some(b'\\') => continue,
                    _ => (true, true),
                };
                if in_file {
                    let hit = if want_old {
                        on_old && old_no == anchor.line
                    } else {
                        on_new && new_no == anchor.line
                    };
                    if hit {
                        return true;
                    }
                }
                if on_old {
                    old_no = old_no.saturating_add(1);
                    old_left = old_left.saturating_sub(1);
                }
                if on_new {
                    new_no = new_no.saturating_add(1);
                    new_left = new_left.saturating_sub(1);
                }
            }
        }
    }
    false
}

fn side_path(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.strip_suffix('\t').unwrap_or(raw);
    if raw == "/dev/null" {
        return None;
    }
    let path = if raw.starts_with('"') {
        unquote(raw)?
    } else {
        raw.to_string()
    };
    Some(
        path.strip_prefix(prefix)
            .map_or_else(|| path.clone(), ToString::to_string),
    )
}

fn unquote(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.bytes();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        let esc = bytes.next()?;
        out.push(match esc {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'0'..=b'7' => {
                let digits = [esc, bytes.next()?, bytes.next()?];
                let text = std::str::from_utf8(&digits).ok()?;
                u8::from_str_radix(text, 8).ok()?
            }
            other => other,
        });
    }
    String::from_utf8(out).ok()
}

fn hunk_header(line: &str) -> Option<(u64, u64, u64, u64)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(u64, u64)> {
        match r.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (a, b) = range(old)?;
    let (c, d) = range(new)?;
    Some((a, b, c, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, line: u64, side: &str) -> LineAnchor {
        LineAnchor {
            file_path: path.into(),
            line,
            side: side.into(),
        }
    }

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,3 @@
 keep
-old two
+new two
 three
@@ -10 +10,2 @@ fn tail() {
 ten
+eleven
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1 +0,0 @@
-bye
\\ No newline at end of file
diff --git a/old_name.rs b/new_name.rs
similarity index 90%
rename from old_name.rs
rename to new_name.rs
--- a/old_name.rs
+++ b/new_name.rs
@@ -2 +2 @@
-x
+y
diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"
--- \"a/caf\\303\\251.rs\"
+++ \"b/caf\\303\\251.rs\"
@@ -1 +1 @@
-@@ -9 +9 @@
+--- a/src/a.rs
";

    #[test]
    fn shows_context_added_and_removed_lines_on_their_side() {
        for (path, line, side) in [
            ("src/a.rs", 1, "old"),
            ("src/a.rs", 1, "new"),
            ("src/a.rs", 2, "old"),
            ("src/a.rs", 2, "new"),
            ("src/a.rs", 3, "old"),
            ("src/a.rs", 3, "new"),
            ("src/a.rs", 10, "old"),
            ("src/a.rs", 11, "new"),
            ("gone.rs", 1, "old"),
            ("new_name.rs", 2, "new"),
            ("old_name.rs", 2, "old"),
            ("café.rs", 1, "new"),
        ] {
            assert!(diff_shows(DIFF, &at(path, line, side)), "{path}:{line} {side}");
        }
    }

    #[test]
    fn rejects_lines_and_files_the_diff_does_not_show() {
        for (path, line, side) in [
            ("does/not/exist.rs", 1, "new"),
            ("src/a.rs", 99_999, "new"),
            ("src/a.rs", 5, "new"),
            ("src/a.rs", 11, "old"),
            ("src/a.rs", 4, "old"),
            ("gone.rs", 1, "new"),
            ("a.rs", 1, "new"),
            ("src/a.rs", 9, "new"),
        ] {
            assert!(!diff_shows(DIFF, &at(path, line, side)), "{path}:{line} {side}");
        }
    }

    #[test]
    fn every_short_hunk_shows_exactly_the_lines_git_numbers_on_each_side() {
        let hunks = (0..5).scan(vec![String::new()], |hunks, _| {
            *hunks = hunks
                .iter()
                .flat_map(|h| [' ', '-', '+', '\\'].map(|kind| format!("{h}{kind}")))
                .collect();
            Some(hunks.clone())
        });
        for hunk in hunks.flatten().filter(|h| !h.ends_with('\\')) {
            let (mut old, mut new) = (3..3, 7..7);
            for kind in hunk.chars() {
                if matches!(kind, ' ' | '-') {
                    old.end += 1;
                }
                if matches!(kind, ' ' | '+') {
                    new.end += 1;
                }
            }
            let lines: String = hunk.chars().map(|kind| format!("{kind}@@ -1 +1 @@\n")).collect();
            let diff = format!(
                "--- a/x\n+++ b/x\n@@ -3,{} +7,{} @@\n{lines}--- a/y\n+++ b/y\n@@ -20 +20 @@\n-y\n+y\n",
                old.end - old.start,
                new.end - new.start
            );
            for line in 0..25_u64 {
                let shown = |path, side| diff_shows(&diff, &at(path, line, side));
                let want = (old.contains(&line), new.contains(&line), line == 20, line == 20);
                let got = (
                    shown("x", "old"),
                    shown("x", "new"),
                    shown("y", "old"),
                    shown("y", "new"),
                );
                assert_eq!(got, want, "{hunk:?} line {line}");
            }
        }
    }
}
