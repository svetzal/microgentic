//! Reading a unified diff's headers: the files it names and how many leading
//! path components to strip.

/// The path each `---` and `+++` header names, without its `a/` or `b/`
/// prefix, in patch order. A file changed in place appears twice;
/// `/dev/null` is left out.
pub(super) fn patch_path_names(patch: &str) -> Vec<&str> {
    patch
        .lines()
        .filter_map(|line| {
            line.strip_prefix("--- ")
                .or_else(|| line.strip_prefix("+++ "))
        })
        .map(|raw| raw.split_whitespace().next().unwrap_or_default())
        .filter(|token| *token != "/dev/null")
        .map(|token| {
            token
                .strip_prefix("a/")
                .or_else(|| token.strip_prefix("b/"))
                .unwrap_or(token)
        })
        .collect()
}

pub(super) fn patch_strip_level(patch: &str) -> u8 {
    for line in patch.lines() {
        if let Some(raw) = line
            .strip_prefix("--- ")
            .or_else(|| line.strip_prefix("+++ "))
        {
            let token = raw.split_whitespace().next().unwrap_or_default();
            if token.starts_with("a/") || token.starts_with("b/") {
                return 1;
            }
        }
        if let Some(raw) = line.strip_prefix("diff --git ")
            && raw.split_whitespace().any(|token| {
                token.starts_with("a/")
                    || token.starts_with("b/")
                    || token.starts_with("\"a/")
                    || token.starts_with("\"b/")
            })
        {
            return 1;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_patch_strip_level_from_headers() {
        assert_eq!(
            patch_strip_level(
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n"
            ),
            1
        );
        assert_eq!(
            patch_strip_level("--- workspace/src/lib.rs\n+++ workspace/src/lib.rs\n"),
            0
        );
    }

    #[test]
    fn patch_path_names_drop_prefixes_timestamps_and_dev_null() {
        let patch = "diff --git a/src/lib.rs b/src/lib.rs\n\
             --- a/src/lib.rs\t2026-01-01\n\
             +++ b/src/lib.rs\n\
             @@ -1 +1 @@\n\
             --- /dev/null\n\
             +++ docs/new.md\n";
        assert_eq!(
            patch_path_names(patch),
            ["src/lib.rs", "src/lib.rs", "docs/new.md"]
        );
    }
}
