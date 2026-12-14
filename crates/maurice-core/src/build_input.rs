//! Change detection for built services (design note §3, issue #41).
//!
//! A built service's **input hash** is a pure function of git object ids at one commit
//! (the Dockerfile, the context's ignore file and every file matched by the service's
//! input patterns) plus the resolved build args and the build target. Nothing here
//! reads a file: the caller lists the tree (`git ls-tree -r <sha>`, which needs no blob
//! in a partial clone) and passes it in. Images are tagged `in-<first 16 hex>`, so an
//! image that already exists for the same inputs is reused instead of rebuilt.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Bump when Maurice changes how it builds, so every service builds once more.
pub const HASH_VERSION: u32 = 1;

/// Built-in build arg variable: the newest commit at or before the target that touched
/// this service's inputs. Stable while the inputs are, so it does not defeat reuse.
pub const SOURCE_COMMIT: &str = "SOURCE_COMMIT";
/// Built-in build arg variable: the target commit. Every commit changes it, so a build
/// arg that uses it rebuilds the service on every commit.
pub const MAURICE_GIT_SHA: &str = "MAURICE_GIT_SHA";

/// One file of a commit's tree, as `git ls-tree -r` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct TreeEntry {
    /// Path from the repository root, `/`-separated.
    pub path: String,
    /// Git object id (blob, or commit for a submodule).
    pub oid: String,
}

/// What a build consumes, as declared on the service.
#[derive(Debug, Clone, Copy)]
pub struct BuildInputs<'a> {
    /// Dockerfile path from the repository root.
    pub dockerfile: &'a str,
    /// Build context directory from the repository root (`.` = the root).
    pub context: &'a str,
    pub target: Option<&'a str>,
    /// Input patterns; empty = the whole build context.
    pub patterns: &'a [String],
    /// Build args as they enter the hash (see [`args_for_hash`]).
    pub args: &'a BTreeMap<String, String>,
}

/// The input hash of a service at one commit and what went into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHash {
    /// sha256 of the canonical description, 64 hex characters.
    pub hash: String,
    /// Patterns as hashed: normalized and sorted; the context pattern when none is declared.
    pub patterns: Vec<String>,
    /// Number of distinct files the patterns matched.
    pub matched: usize,
    /// Dockerfile path as hashed.
    pub dockerfile: String,
    pub dockerfile_oid: String,
    /// The context's `.containerignore` or `.dockerignore`, when there is one.
    pub ignore_path: Option<String>,
    pub ignore_oid: Option<String>,
}

impl InputHash {
    /// Image tag for these inputs: `in-<first 16 hex>`.
    pub fn tag(&self) -> String {
        format!("in-{}", &self.hash[..16])
    }

    /// Git pathspecs equivalent to the inputs (patterns, Dockerfile, ignore file), for
    /// `git log` / `git diff` restricted to them.
    pub fn pathspecs(&self) -> Vec<String> {
        let mut specs: Vec<String> = self
            .patterns
            .iter()
            .map(|p| format!(":(glob){p}"))
            .collect();
        specs.push(format!(":(literal){}", self.dockerfile));
        if let Some(f) = &self.ignore_path {
            specs.push(format!(":(literal){f}"));
        }
        specs
    }

    /// The record kept per deployment (`deployments.inputs`): enough to explain a
    /// decision; the file list is recomputable from git.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "v": HASH_VERSION,
            "patterns": self.patterns,
            "matched": self.matched,
            "dockerfile": self.dockerfile_oid,
            "ignore": self.ignore_oid,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("Dockerfile '{0}' does not exist at this commit")]
    DockerfileMissing(String),
    #[error("input pattern(s) match no file at this commit: {}", .0.join(", "))]
    MatchesNothing(Vec<String>),
    #[error("input pattern '{0}': {1}")]
    InvalidPattern(String, String),
}

/// Context directory in one spelling: `.` for the root, otherwise without `./` or a
/// trailing slash.
pub fn normalize_context(context: &str) -> String {
    let c = context
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/');
    if c.is_empty() || c == "." {
        ".".into()
    } else {
        c.to_string()
    }
}

fn ignore_candidates(context: &str) -> [String; 2] {
    let ctx = normalize_context(context);
    let at = |f: &str| {
        if ctx == "." {
            f.to_string()
        } else {
            format!("{ctx}/{f}")
        }
    };
    // Podman reads `.containerignore` first, then `.dockerignore`, from the context dir.
    [at(".containerignore"), at(".dockerignore")]
}

/// The ignore file Podman would use for `context` and its object id, if the tree has one.
fn ignore_file<'t>(context: &str, tree: &'t [TreeEntry]) -> Option<&'t TreeEntry> {
    ignore_candidates(context)
        .iter()
        .find_map(|f| tree.iter().find(|e| &e.path == f))
}

/// Check and normalize one input pattern. Supported: `*` and `?` within a path segment,
/// `**` as a whole segment for any depth, `[abc]` / `[a-z]` / `[!a]` classes. A pattern
/// without wildcards names a file or a whole directory; a trailing `/` means the
/// directory's contents.
pub fn normalize_pattern(p: &str) -> Result<String, String> {
    let mut s = p.trim().to_string();
    if let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    if s.is_empty() {
        return Err("empty pattern".into());
    }
    if s.starts_with('/') {
        return Err("must be relative to the repository root".into());
    }
    if s.starts_with('!') || s.starts_with(':') || s.starts_with('-') {
        return Err("negation, pathspec magic and leading '-' are not supported".into());
    }
    if s.contains('\0') || s.contains('\\') || s.contains('\n') {
        return Err("contains a NUL, backslash or newline".into());
    }
    if s.ends_with('/') {
        s.push_str("**");
    }
    for seg in s.split('/') {
        if seg.is_empty() {
            return Err("empty path segment".into());
        }
        if seg == "." || seg == ".." {
            return Err("'.' and '..' segments are not allowed".into());
        }
        if seg.contains("**") && seg != "**" {
            return Err("'**' must be a whole path segment".into());
        }
        let mut open = false;
        for c in seg.chars() {
            match c {
                '[' if !open => open = true,
                ']' if open => open = false,
                _ => {}
            }
        }
        if open {
            return Err("unclosed '['".into());
        }
    }
    Ok(s)
}

fn has_wildcard(p: &str) -> bool {
    p.contains(['*', '?', '['])
}

/// Whether `path` (a file path from the repository root) matches a normalized pattern.
pub fn pattern_matches(pattern: &str, path: &str) -> bool {
    if !has_wildcard(pattern) {
        return path == pattern
            || path
                .strip_prefix(pattern)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    match_segments(&p, &s)
}

fn match_segments(p: &[&str], s: &[&str]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((&"**", rest)) => (0..=s.len()).any(|i| match_segments(rest, &s[i..])),
        Some((first, rest)) => match s.split_first() {
            Some((seg, srest)) => segment_matches(first, seg) && match_segments(rest, srest),
            None => false,
        },
    }
}

/// One path segment against one pattern segment (`*`, `?`, classes).
fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ti));
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((ok, next)) = class_matches(&p, pi, t[ti])
                        && ok
                    {
                        pi = next;
                        ti += 1;
                        continue;
                    }
                }
                c if c == t[ti] => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, st)) => {
                pi = sp + 1;
                ti = st + 1;
                star = Some((sp, st + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// `[...]` at `p[start]` against `c`: (matched, index after the class).
fn class_matches(p: &[char], start: usize, c: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negate = matches!(p.get(i), Some('!') | Some('^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() && (first || p[i] != ']') {
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if p[i] <= c && c <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == c {
                matched = true;
            }
            i += 1;
        }
    }
    (i < p.len()).then_some((matched != negate, i + 1))
}

#[derive(Serialize)]
struct Canonical<'a> {
    v: u32,
    dockerfile: (&'a str, &'a str),
    context: &'a str,
    ignore: Option<&'a str>,
    target: Option<&'a str>,
    inputs: Vec<(&'a str, Vec<(&'a str, &'a str)>)>,
    args: &'a BTreeMap<String, String>,
    /// Secret name → version; build secrets do not exist yet.
    build_secrets: BTreeMap<String, u32>,
    /// `FROM` reference → digest; v2.
    base_images: BTreeMap<String, String>,
}

/// Compute the input hash of a build at one commit from that commit's tree.
pub fn input_hash(tree: &[TreeEntry], b: &BuildInputs<'_>) -> Result<InputHash, InputError> {
    let context = normalize_context(b.context);
    let dockerfile = b.dockerfile.trim().trim_start_matches("./");
    let dockerfile_oid = tree
        .iter()
        .find(|e| e.path == dockerfile)
        .map(|e| e.oid.as_str())
        .ok_or_else(|| InputError::DockerfileMissing(dockerfile.to_string()))?;
    let ignore = ignore_file(&context, tree);
    let ignore_oid = ignore.map(|e| e.oid.as_str());

    let mut patterns: Vec<String> = Vec::new();
    if b.patterns.is_empty() {
        // No declared inputs: the whole build context (safe, rebuilds often). The ignore
        // file is hashed but not applied, which can only rebuild more, never less.
        patterns.push(if context == "." {
            "**".into()
        } else {
            format!("{context}/**")
        });
    } else {
        for p in b.patterns {
            let n = normalize_pattern(p).map_err(|e| InputError::InvalidPattern(p.clone(), e))?;
            patterns.push(n);
        }
    }
    patterns.sort();
    patterns.dedup();

    let mut inputs = Vec::with_capacity(patterns.len());
    let mut unmatched = Vec::new();
    let mut all: std::collections::BTreeSet<&str> = Default::default();
    for p in &patterns {
        let files: Vec<(&str, &str)> = tree
            .iter()
            .filter(|e| pattern_matches(p, &e.path))
            .map(|e| (e.path.as_str(), e.oid.as_str()))
            .collect();
        if files.is_empty() {
            unmatched.push(p.clone());
        }
        all.extend(files.iter().map(|(path, _)| *path));
        inputs.push((p.as_str(), files));
    }
    if !unmatched.is_empty() {
        return Err(InputError::MatchesNothing(unmatched));
    }
    let canonical = Canonical {
        v: HASH_VERSION,
        dockerfile: (dockerfile, dockerfile_oid),
        context: &context,
        ignore: ignore_oid,
        target: b.target.map(str::trim).filter(|t| !t.is_empty()),
        inputs,
        args: b.args,
        build_secrets: BTreeMap::new(),
        base_images: BTreeMap::new(),
    };
    let json = serde_json::to_vec(&canonical).expect("canonical form serializes");
    let hash = hex::encode(Sha256::digest(&json));
    let matched = all.len();
    Ok(InputHash {
        hash,
        patterns: patterns.clone(),
        matched,
        dockerfile: dockerfile.to_string(),
        dockerfile_oid: dockerfile_oid.to_string(),
        ignore_path: ignore.map(|e| e.path.clone()),
        ignore_oid: ignore_oid.map(str::to_string),
    })
}

/// A stand-in tree for agents that cannot read a repository (`serve --dry-run`): the
/// Dockerfile plus one plausible file per input pattern (the whole context when none is
/// declared), all with the same placeholder object id, so a dry-run plan hashes, names
/// the image and reports "unchanged" on a second deploy instead of failing.
pub fn synthetic_tree(b: &BuildInputs<'_>) -> Vec<TreeEntry> {
    const OID: &str = "0000000000000000000000000000000000000000";
    let context = normalize_context(b.context);
    let mut paths = vec![b.dockerfile.trim().trim_start_matches("./").to_string()];
    let patterns: Vec<String> = if b.patterns.is_empty() {
        vec![if context == "." {
            "**".into()
        } else {
            format!("{context}/**")
        }]
    } else {
        b.patterns
            .iter()
            .filter_map(|p| normalize_pattern(p).ok())
            .collect()
    };
    for p in &patterns {
        if let Some(sample) = sample_path(p)
            && pattern_matches(p, &sample)
        {
            paths.push(sample);
        }
    }
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .map(|path| TreeEntry {
            path,
            oid: OID.into(),
        })
        .collect()
}

/// A file path that a normalized pattern matches, when one is easy to name.
fn sample_path(pattern: &str) -> Option<String> {
    let mut segs: Vec<String> = Vec::new();
    for seg in pattern.split('/') {
        if seg == "**" {
            continue;
        }
        let mut out = String::new();
        let mut chars = seg.chars();
        while let Some(c) = chars.next() {
            match c {
                '*' => {}
                '?' => out.push('x'),
                '[' => {
                    let first = chars.next()?;
                    if first == '!' || first == '^' {
                        return None;
                    }
                    out.push(first);
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                    }
                }
                c => out.push(c),
            }
        }
        segs.push(if out.is_empty() { "x".into() } else { out });
    }
    // A trailing `**` (a directory) or a literal directory: name a file inside it.
    if pattern.ends_with("**") || !has_wildcard(pattern) && !pattern.contains('.') {
        segs.push("file".into());
    }
    if segs.is_empty() {
        segs.push("file".into());
    }
    Some(segs.join("/"))
}

fn replace_var(value: &str, name: &str, with: &str) -> String {
    value.replace(&format!("${{{name}}}"), with)
}

/// Whether any build arg refers to the built-in `name` as `${name}`.
pub fn uses_builtin(args: &BTreeMap<String, String>, name: &str) -> bool {
    let needle = format!("${{{name}}}");
    args.values().any(|v| v.contains(&needle))
}

/// Build args as they enter the hash: `${MAURICE_GIT_SHA}` becomes the target commit
/// (so such a service changes on every commit); `${SOURCE_COMMIT}` stays as written,
/// because it follows from the inputs that are hashed anyway.
pub fn args_for_hash(args: &BTreeMap<String, String>, commit: &str) -> BTreeMap<String, String> {
    args.iter()
        .map(|(k, v)| (k.clone(), replace_var(v, MAURICE_GIT_SHA, commit)))
        .collect()
}

/// Build args as passed to `podman build`, with both built-ins substituted.
pub fn args_for_build(
    args: &BTreeMap<String, String>,
    commit: &str,
    input_commit: &str,
) -> BTreeMap<String, String> {
    args.iter()
        .map(|(k, v)| {
            let v = replace_var(v, MAURICE_GIT_SHA, commit);
            (k.clone(), replace_var(&v, SOURCE_COMMIT, input_commit))
        })
        .collect()
}

/// What the latest deployment of a service was built from.
#[derive(Debug, Clone, Copy)]
pub struct LastBuild<'a> {
    pub input_hash: &'a str,
    /// Commit the inputs were last changed in, when known.
    pub input_commit: Option<&'a str>,
}

/// What a deploy does with a built service's image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildDecision {
    /// Same inputs as the latest deployment, and its image is still there.
    Unchanged { since: Option<String> },
    /// The inputs differ from the latest deployment, but an image for them exists
    /// (another environment, a revert, another branch with the same tree).
    Reuse,
    /// Build the image; `forced` ignores an existing image and every cache.
    Build { forced: bool },
}

/// Decide between unchanged, reuse and build. `image_exists` is about the tag of the
/// *current* inputs.
pub fn decide(
    last: Option<LastBuild<'_>>,
    hash: &str,
    image_exists: bool,
    force: bool,
) -> BuildDecision {
    if force {
        return BuildDecision::Build { forced: true };
    }
    if !image_exists {
        return BuildDecision::Build { forced: false };
    }
    match last {
        Some(l) if l.input_hash == hash => BuildDecision::Unchanged {
            since: l.input_commit.map(str::to_string),
        },
        _ => BuildDecision::Reuse,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> Vec<TreeEntry> {
        files
            .iter()
            .map(|(p, o)| TreeEntry {
                path: p.to_string(),
                oid: o.to_string(),
            })
            .collect()
    }

    fn monorepo() -> Vec<TreeEntry> {
        tree(&[
            ("README.md", "r1"),
            ("docker/app.Dockerfile", "d1"),
            ("docker/site.Dockerfile", "w1"),
            ("package.json", "p1"),
            ("pnpm-lock.yaml", "l1"),
            ("services/api/src/main.ts", "a1"),
            ("services/api/package.json", "a2"),
            ("services/worker/src/main.ts", "k1"),
            ("packages/shared/index.ts", "s1"),
            ("apps/site/index.html", "h1"),
        ])
    }

    fn api_patterns() -> Vec<String> {
        [
            "services/api/**",
            "packages/shared/**",
            "package.json",
            "pnpm-lock.yaml",
        ]
        .map(String::from)
        .to_vec()
    }

    fn hash_of(t: &[TreeEntry], patterns: &[String], args: &BTreeMap<String, String>) -> String {
        input_hash(
            t,
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns,
                args,
            },
        )
        .unwrap()
        .hash
    }

    fn set(t: &mut [TreeEntry], path: &str, oid: &str) {
        t.iter_mut().find(|e| e.path == path).unwrap().oid = oid.into();
    }

    #[test]
    fn synthetic_tree_satisfies_the_declared_inputs() {
        let args = BTreeMap::new();
        let patterns: Vec<String> = [
            "apps/api/",
            "packages/*/src/**/*.ts",
            "pnpm-lock.yaml",
            "deploy/node.Dockerfile",
            "apps/[ab]pp/index.?s",
            "Makefile",
        ]
        .map(String::from)
        .to_vec();
        for (context, patterns) in [(".", patterns.clone()), ("apps/api", vec![])] {
            let b = BuildInputs {
                dockerfile: "./deploy/node.Dockerfile",
                context,
                target: None,
                patterns: &patterns,
                args: &args,
            };
            let tree = synthetic_tree(&b);
            input_hash(&tree, &b).unwrap();
        }
    }

    #[test]
    fn same_tree_same_hash() {
        let args = BTreeMap::from([("SERVICE".to_string(), "api".to_string())]);
        let a = hash_of(&monorepo(), &api_patterns(), &args);
        assert_eq!(a, hash_of(&monorepo(), &api_patterns(), &args));
        assert_eq!(a.len(), 64);
        // Order and duplicates of patterns do not matter.
        let mut shuffled = api_patterns();
        shuffled.reverse();
        shuffled.push("package.json".into());
        assert_eq!(a, hash_of(&monorepo(), &shuffled, &args));
    }

    #[test]
    fn change_inside_inputs_changes_the_hash() {
        let args = BTreeMap::new();
        let before = hash_of(&monorepo(), &api_patterns(), &args);
        for path in [
            "services/api/src/main.ts",
            "packages/shared/index.ts",
            "pnpm-lock.yaml",
            "docker/app.Dockerfile",
        ] {
            let mut t = monorepo();
            set(&mut t, path, "changed");
            assert_ne!(before, hash_of(&t, &api_patterns(), &args), "{path}");
        }
        // A new file under an input directory counts too.
        let mut t = monorepo();
        t.push(TreeEntry {
            path: "services/api/src/new.ts".into(),
            oid: "n1".into(),
        });
        assert_ne!(before, hash_of(&t, &api_patterns(), &args));
    }

    #[test]
    fn change_outside_inputs_keeps_the_hash() {
        let args = BTreeMap::new();
        let before = hash_of(&monorepo(), &api_patterns(), &args);
        for path in [
            "README.md",
            "services/worker/src/main.ts",
            "apps/site/index.html",
            "docker/site.Dockerfile",
        ] {
            let mut t = monorepo();
            set(&mut t, path, "changed");
            assert_eq!(before, hash_of(&t, &api_patterns(), &args), "{path}");
        }
    }

    #[test]
    fn build_args_and_target_change_the_hash() {
        let a = BTreeMap::from([("SERVICE".to_string(), "api".to_string())]);
        let b = BTreeMap::from([("SERVICE".to_string(), "worker".to_string())]);
        assert_ne!(
            hash_of(&monorepo(), &api_patterns(), &a),
            hash_of(&monorepo(), &api_patterns(), &b)
        );
        let with_target = |target| {
            input_hash(
                &monorepo(),
                &BuildInputs {
                    dockerfile: "docker/app.Dockerfile",
                    context: ".",
                    target,
                    patterns: &api_patterns(),
                    args: &a,
                },
            )
            .unwrap()
            .hash
        };
        assert_ne!(with_target(None), with_target(Some("api")));
        assert_eq!(with_target(None), with_target(Some("  ")));
    }

    #[test]
    fn no_patterns_means_the_whole_context() {
        let args = BTreeMap::new();
        let before = hash_of(&monorepo(), &[], &args);
        let mut t = monorepo();
        set(&mut t, "README.md", "changed");
        assert_ne!(before, hash_of(&t, &[], &args), "anything in the context");

        let sub = |t: &[TreeEntry]| {
            input_hash(
                t,
                &BuildInputs {
                    dockerfile: "docker/app.Dockerfile",
                    context: "services/api/",
                    target: None,
                    patterns: &[],
                    args: &args,
                },
            )
            .unwrap()
        };
        let h = sub(&monorepo());
        assert_eq!(h.patterns, ["services/api/**"]);
        assert_eq!(h.matched, 2);
        assert_eq!(h.hash, sub(&t).hash, "README is outside services/api");
    }

    #[test]
    fn ignore_file_is_an_input() {
        let args = BTreeMap::new();
        let mut t = monorepo();
        t.push(TreeEntry {
            path: ".dockerignore".into(),
            oid: "i1".into(),
        });
        let h = input_hash(
            &t,
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns: &api_patterns(),
                args: &args,
            },
        )
        .unwrap();
        assert_eq!(h.ignore_oid.as_deref(), Some("i1"));
        let mut t2 = t.clone();
        set(&mut t2, ".dockerignore", "i2");
        assert_ne!(h.hash, hash_of(&t2, &api_patterns(), &args));
        // .containerignore wins over .dockerignore.
        t.push(TreeEntry {
            path: ".containerignore".into(),
            oid: "c1".into(),
        });
        let h = input_hash(
            &t,
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns: &api_patterns(),
                args: &args,
            },
        )
        .unwrap();
        assert_eq!(h.ignore_oid.as_deref(), Some("c1"));
    }

    #[test]
    fn a_pattern_that_matches_nothing_is_an_error() {
        let args = BTreeMap::new();
        let r = input_hash(
            &monorepo(),
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns: &["services/apii/**".into(), "package.json".into()],
                args: &args,
            },
        );
        assert_eq!(
            r,
            Err(InputError::MatchesNothing(vec!["services/apii/**".into()]))
        );
        let r = input_hash(
            &monorepo(),
            &BuildInputs {
                dockerfile: "Dockerfile",
                context: ".",
                target: None,
                patterns: &[],
                args: &args,
            },
        );
        assert_eq!(r, Err(InputError::DockerfileMissing("Dockerfile".into())));
    }

    #[test]
    fn glob_semantics() {
        assert!(pattern_matches("services/api/**", "services/api/src/a.ts"));
        assert!(!pattern_matches("services/api/**", "services/apiary/x"));
        assert!(pattern_matches("services/api", "services/api/src/a.ts"));
        assert!(!pattern_matches("services/api", "services/apiary/x"));
        assert!(pattern_matches("package.json", "package.json"));
        assert!(!pattern_matches(
            "package.json",
            "services/api/package.json"
        ));
        assert!(pattern_matches("**/package.json", "package.json"));
        assert!(pattern_matches(
            "**/package.json",
            "services/api/package.json"
        ));
        assert!(pattern_matches(
            "services/*/src/*.ts",
            "services/api/src/main.ts"
        ));
        assert!(!pattern_matches("services/*.ts", "services/api/main.ts"));
        assert!(pattern_matches("*.json", "tsconfig.json"));
        assert!(!pattern_matches("*.json", "a/tsconfig.json"));
        assert!(pattern_matches("a/**/z.txt", "a/z.txt"));
        assert!(pattern_matches("a/**/z.txt", "a/b/c/z.txt"));
        assert!(pattern_matches("file?.txt", "file1.txt"));
        assert!(!pattern_matches("file?.txt", "file12.txt"));
        assert!(pattern_matches("v[0-9].txt", "v3.txt"));
        assert!(!pattern_matches("v[!0-9].txt", "v3.txt"));
        assert!(pattern_matches("v[!0-9].txt", "vx.txt"));
        assert!(pattern_matches("a*b*c", "aXXbYYc"));
        assert!(!pattern_matches("a*b*c", "aXXbYY"));
    }

    #[test]
    fn pattern_validation() {
        assert_eq!(
            normalize_pattern("./services/api/").unwrap(),
            "services/api/**"
        );
        assert_eq!(normalize_pattern(" package.json ").unwrap(), "package.json");
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "!a",
            ":(glob)a",
            "-x",
            "a//b",
            "a**/b",
            "v[0-9",
            "a\\b",
        ] {
            assert!(normalize_pattern(bad).is_err(), "{bad:?}");
        }
        let r = input_hash(
            &monorepo(),
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns: &["../secret".into()],
                args: &BTreeMap::new(),
            },
        );
        assert!(matches!(r, Err(InputError::InvalidPattern(..))));
    }

    #[test]
    fn builtins() {
        let args = BTreeMap::from([
            ("SOURCE_COMMIT".to_string(), "${SOURCE_COMMIT}".to_string()),
            ("PLAIN".to_string(), "x".to_string()),
        ]);
        let h1 = args_for_hash(&args, "aaa");
        let h2 = args_for_hash(&args, "bbb");
        assert_eq!(
            h1, h2,
            "SOURCE_COMMIT does not change with the target commit"
        );
        assert_eq!(h1["SOURCE_COMMIT"], "${SOURCE_COMMIT}");
        let b = args_for_build(&args, "aaa", "ccc");
        assert_eq!(b["SOURCE_COMMIT"], "ccc");
        assert!(uses_builtin(&args, SOURCE_COMMIT));
        assert!(!uses_builtin(&args, MAURICE_GIT_SHA));

        let per_commit = BTreeMap::from([("REV".to_string(), "v-${MAURICE_GIT_SHA}".to_string())]);
        assert_ne!(
            args_for_hash(&per_commit, "aaa"),
            args_for_hash(&per_commit, "bbb")
        );
        assert_eq!(args_for_build(&per_commit, "aaa", "ccc")["REV"], "v-aaa");
    }

    #[test]
    fn decisions() {
        let last = LastBuild {
            input_hash: "h1",
            input_commit: Some("abc"),
        };
        assert_eq!(
            decide(Some(last), "h1", true, false),
            BuildDecision::Unchanged {
                since: Some("abc".into())
            }
        );
        assert_eq!(decide(Some(last), "h2", true, false), BuildDecision::Reuse);
        assert_eq!(decide(None, "h1", true, false), BuildDecision::Reuse);
        assert_eq!(
            decide(Some(last), "h1", false, false),
            BuildDecision::Build { forced: false },
            "the image is gone: build again"
        );
        assert_eq!(
            decide(Some(last), "h2", false, false),
            BuildDecision::Build { forced: false }
        );
        assert_eq!(
            decide(Some(last), "h1", true, true),
            BuildDecision::Build { forced: true }
        );
        assert_eq!(
            decide(None, "h1", false, true),
            BuildDecision::Build { forced: true }
        );
    }

    #[test]
    fn tag_and_pathspecs() {
        let h = input_hash(
            &monorepo(),
            &BuildInputs {
                dockerfile: "docker/app.Dockerfile",
                context: ".",
                target: None,
                patterns: &api_patterns(),
                args: &BTreeMap::new(),
            },
        )
        .unwrap();
        assert_eq!(h.tag(), format!("in-{}", &h.hash[..16]));
        let specs = h.pathspecs();
        assert!(specs.contains(&":(glob)services/api/**".to_string()));
        assert!(specs.contains(&":(literal)docker/app.Dockerfile".to_string()));
        assert_eq!(h.matched, 5);
    }
}
