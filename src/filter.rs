use regex::Regex;
use regex::RegexBuilder;
use std::collections::HashSet;
use std::path::Path;

/// Rejects events whose path contains an excluded directory name at any depth,
/// or that fail the configured include/exclude regular expressions.
#[derive(Debug)]
pub struct PathFilter {
    root: String,
    excluded: HashSet<String>,
    fold_case: bool,
    /// 白名单：非空时相对路径必须命中其一才被监听。
    include: Vec<Regex>,
    /// 黑名单：相对路径命中其一即被排除。
    exclude: Vec<Regex>,
}

fn normalize(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string()
}

/// 正则同时匹配相对路径本身与带前导 `/` 的形式：
/// `\.rs$` 能命中 `src/main.rs`，`/gen/` 也能命中 `gen/out.rs`。
fn matches_any(patterns: &[Regex], relative: &str) -> bool {
    let slashed = format!("/{relative}");
    patterns
        .iter()
        .any(|re| re.is_match(relative) || re.is_match(&slashed))
}

impl PathFilter {
    pub fn new(
        root: &Path,
        excluded: &[String],
        include_patterns: &[String],
        exclude_patterns: &[String],
    ) -> Result<Self, String> {
        let fold_case = cfg!(windows);
        let set = excluded
            .iter()
            .map(|name| {
                if fold_case {
                    name.to_lowercase()
                } else {
                    name.clone()
                }
            })
            .collect();
        let compile = |list: &[String], kind: &str| -> Result<Vec<Regex>, String> {
            list.iter()
                .map(|pattern| {
                    RegexBuilder::new(pattern)
                        .case_insensitive(fold_case)
                        .build()
                        .map_err(|error| format!("invalid {kind} regex '{pattern}': {error}"))
                })
                .collect()
        };
        Ok(Self {
            root: normalize(root),
            excluded: set,
            fold_case,
            include: compile(include_patterns, "include_patterns")?,
            exclude: compile(exclude_patterns, "exclude_patterns")?,
        })
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn is_excluded(&self, path: &Path) -> bool {
        let full = normalize(path);
        let relative = match full.strip_prefix(&self.root) {
            Some(rest) => rest.trim_start_matches('/'),
            None => {
                // An absolute path outside the watched tree is never ours to watch.
                // Relative paths can still come from notify and are checked by segment.
                if path.is_absolute() {
                    return true;
                }
                full.as_str()
            }
        };
        if relative.is_empty() {
            return true;
        }
        if relative == ".." || relative.starts_with("../") {
            return true;
        }
        // 目录名排除（任意深度）
        let by_dir = relative.split('/').any(|segment| {
            if segment.is_empty() {
                return false;
            }
            let key = if self.fold_case {
                segment.to_lowercase()
            } else {
                segment.to_string()
            };
            self.excluded.contains(&key)
        });
        if by_dir {
            return true;
        }
        // 黑名单正则
        if !self.exclude.is_empty() && matches_any(&self.exclude, relative) {
            return true;
        }
        // 白名单正则：非空时必须命中其一
        if !self.include.is_empty() && !matches_any(&self.include, relative) {
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn filter() -> PathFilter {
        let excludes = [".git".to_string(), "bin".to_string(), "obj".to_string()];
        PathFilter::new(Path::new("D:/work/repo"), &excludes, &[], &[]).unwrap()
    }

    #[test]
    fn excludes_git_bin_obj_at_any_depth() {
        let f = filter();
        for path in [
            "D:/work/repo/.git/config",
            "D:/work/repo/.git/objects/ab/cd",
            "D:/work/repo/src/bin/Debug/app.dll",
            "D:/work/repo/src/obj/Release/app.o",
            "D:/work/repo/bin/x",
            "D:/work/repo/obj/y",
        ] {
            assert!(f.is_excluded(&PathBuf::from(path)), "should exclude {path}");
        }
    }

    #[test]
    fn allows_normal_paths() {
        let f = filter();
        for path in [
            "D:/work/repo/src/main.rs",
            "D:/work/repo/Cargo.toml",
            "D:/work/repo/Dockerfile",
            "D:/work/repo/objserve/keep.txt",
        ] {
            assert!(!f.is_excluded(&PathBuf::from(path)), "should allow {path}");
        }
    }

    #[test]
    fn rejects_root_itself_and_paths_outside_root() {
        let f = filter();
        assert!(f.is_excluded(Path::new("D:/work/repo")));
        assert!(f.is_excluded(Path::new("D:/work/other/file.txt")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_are_case_insensitive() {
        let f = filter();
        assert!(f.is_excluded(Path::new(r"D:\work\repo\.GIT\config")));
        assert!(f.is_excluded(Path::new(r"D:\work\repo\src\BIN\x.dll")));
    }

    #[test]
    fn include_whitelist_filters_by_relative_path() {
        let includes = [r"\.rs$".to_string(), "README".to_string()];
        let f = PathFilter::new(Path::new("D:/work/repo"), &[], &includes, &[]).unwrap();
        assert!(!f.is_excluded(Path::new("D:/work/repo/src/main.rs")));
        assert!(!f.is_excluded(Path::new("D:/work/repo/README.md")));
        assert!(f.is_excluded(Path::new("D:/work/repo/notes.txt")));
        assert!(f.is_excluded(Path::new("D:/work/repo/src/main.rs.bak")));
    }

    #[test]
    fn exclude_regex_filters_by_relative_path() {
        let excludes = [r"/gen/".to_string()];
        let f = PathFilter::new(Path::new("D:/work/repo"), &[], &[], &excludes).unwrap();
        assert!(f.is_excluded(Path::new("D:/work/repo/gen/out.rs")));
        assert!(f.is_excluded(Path::new("D:/work/repo/src/gen/snap.rs")));
        assert!(!f.is_excluded(Path::new("D:/work/repo/src/main.rs")));
    }

    #[test]
    fn include_and_exclude_combine() {
        let includes = [r"\.rs$".to_string()];
        let excludes = [r"/gen/".to_string()];
        let f = PathFilter::new(Path::new("D:/work/repo"), &[], &includes, &excludes).unwrap();
        assert!(!f.is_excluded(Path::new("D:/work/repo/src/main.rs")));
        assert!(f.is_excluded(Path::new("D:/work/repo/README.md")), "whitelist");
        assert!(f.is_excluded(Path::new("D:/work/repo/gen/out.rs")), "blacklist");
    }

    #[test]
    fn invalid_regex_is_reported() {
        let bad = ["[unterminated".to_string()];
        let error = PathFilter::new(Path::new("D:/work/repo"), &[], &[], &bad).unwrap_err();
        assert!(error.contains("exclude_patterns"), "{error}");
        assert!(error.contains("unterminated"), "{error}");
    }
}
