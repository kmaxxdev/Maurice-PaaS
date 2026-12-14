//! Backups as data (ADR-013): the manifest stored next to a dump, how a restored copy
//! is compared with it, which backups retention keeps, schedules and target fields.
//! No I/O here; the panel streams the bytes and calls these.

use serde::{Deserialize, Serialize};

/// Version of the manifest layout; readers refuse a newer one.
pub const MANIFEST_FORMAT: u32 = 1;

/// Rows of one table, as counted in the dump's snapshot or in a restored copy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TableCount {
    pub schema: String,
    pub table: String,
    pub rows: u64,
}

impl TableCount {
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.schema, self.table)
    }
}

/// The dump object a manifest describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpInfo {
    /// Object key inside the bucket.
    pub key: String,
    /// `pg_dump-custom` for PostgreSQL.
    pub format: String,
    pub size: u64,
    /// Lowercase hex SHA-256 of the object's bytes.
    pub sha256: String,
}

/// Written as `<dump>.manifest.json` next to every dump. Everything needed to check a
/// restore without the panel's database: the counts were taken in the same snapshot
/// the dump was taken from (`consistency = "snapshot"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// `postgres`; further kinds bring their own `engine` details.
    pub kind: String,
    pub backup_id: String,
    pub workspace: String,
    pub environment: String,
    pub service: String,
    /// Image the service ran when the dump was taken; a verify restores into it.
    pub image: String,
    /// RFC 3339, UTC.
    pub created_at: String,
    /// How the counts relate to the dump: `snapshot` = the same exported snapshot.
    pub consistency: String,
    pub engine: EngineInfo,
    pub dump: DumpInfo,
    pub tables: Vec<TableCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineInfo {
    /// `server_version` of the source.
    pub server_version: String,
    /// Database that was dumped.
    pub database: String,
    /// The exported snapshot pg_dump ran in.
    pub snapshot: String,
}

impl Manifest {
    pub fn total_rows(&self) -> u64 {
        self.tables.iter().map(|t| t.rows).sum()
    }
}

/// One table whose count differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mismatch {
    pub table: String,
    pub expected: u64,
    pub actual: u64,
}

/// Result of comparing a restored copy with a manifest, table by table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub tables: usize,
    pub matched: usize,
    pub mismatched: Vec<Mismatch>,
    /// In the manifest, absent from the copy.
    pub missing: Vec<String>,
    /// In the copy, absent from the manifest.
    pub extra: Vec<String>,
}

impl Comparison {
    pub fn passed(&self) -> bool {
        self.mismatched.is_empty() && self.missing.is_empty() && self.extra.is_empty()
    }

    /// One line for logs and the CLI.
    pub fn summary(&self) -> String {
        if self.passed() {
            return format!("{} of {} tables match", self.matched, self.tables);
        }
        let mut parts = vec![format!("{} of {} tables match", self.matched, self.tables)];
        for m in self.mismatched.iter().take(5) {
            parts.push(format!("{}: {} != {}", m.table, m.actual, m.expected));
        }
        if self.mismatched.len() > 5 {
            parts.push(format!("{} more differ", self.mismatched.len() - 5));
        }
        if !self.missing.is_empty() {
            parts.push(format!("missing: {}", self.missing.join(", ")));
        }
        if !self.extra.is_empty() {
            parts.push(format!("unexpected: {}", self.extra.join(", ")));
        }
        parts.join("; ")
    }
}

/// Compare the counts of a restored copy with the manifest's.
pub fn compare_counts(expected: &[TableCount], actual: &[TableCount]) -> Comparison {
    use std::collections::BTreeMap;
    let want: BTreeMap<String, u64> = expected.iter().map(|t| (t.qualified(), t.rows)).collect();
    let have: BTreeMap<String, u64> = actual.iter().map(|t| (t.qualified(), t.rows)).collect();
    let mut c = Comparison {
        tables: want.len(),
        ..Default::default()
    };
    for (name, &rows) in &want {
        match have.get(name) {
            Some(&n) if n == rows => c.matched += 1,
            Some(&n) => c.mismatched.push(Mismatch {
                table: name.clone(),
                expected: rows,
                actual: n,
            }),
            None => c.missing.push(name.clone()),
        }
    }
    c.extra = have
        .keys()
        .filter(|k| !want.contains_key(*k))
        .cloned()
        .collect();
    c
}

/// How many backups a policy keeps. Both zero = keep everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Retention {
    /// The newest N.
    pub keep_last: u32,
    /// The newest backup of each UTC day, for the last D days (today included).
    pub keep_daily_days: u32,
}

impl Retention {
    pub fn keeps_everything(&self) -> bool {
        self.keep_last == 0 && self.keep_daily_days == 0
    }
}

/// Indices into `taken_at` (Unix seconds of successful backups, any order) that
/// retention deletes. The newest backup is never deleted.
pub fn expired(taken_at: &[i64], r: Retention, now: i64) -> Vec<usize> {
    if r.keeps_everything() || taken_at.is_empty() {
        return vec![];
    }
    let mut order: Vec<usize> = (0..taken_at.len()).collect();
    // Newest first; ties by index keep the result deterministic.
    order.sort_by(|&a, &b| taken_at[b].cmp(&taken_at[a]).then(a.cmp(&b)));
    let mut keep = vec![false; taken_at.len()];
    keep[order[0]] = true;
    for &i in order.iter().take(r.keep_last as usize) {
        keep[i] = true;
    }
    if r.keep_daily_days > 0 {
        let today = now.div_euclid(86_400);
        let first_day = today - i64::from(r.keep_daily_days) + 1;
        let mut seen_days = std::collections::HashSet::new();
        for &i in &order {
            let day = taken_at[i].div_euclid(86_400);
            if day >= first_day && day <= today && seen_days.insert(day) {
                keep[i] = true;
            }
        }
    }
    let mut out: Vec<usize> = (0..taken_at.len()).filter(|&i| !keep[i]).collect();
    out.sort_unstable();
    out
}

/// A schedule as the operator writes it, turned into a systemd `OnCalendar=` value:
/// `hourly`, `daily`, `weekly`, `daily@03:30`, `<N>m` (N divides 60), `<N>h` (N divides
/// 24), or an `OnCalendar=` expression as it is (`Mon..Fri *-*-* 02:00:00`).
pub fn on_calendar(every: &str) -> Result<String, String> {
    let s = every.trim();
    if s.is_empty() {
        return Err("schedule must not be empty".into());
    }
    match s {
        "hourly" | "daily" | "weekly" | "monthly" => return Ok(s.to_string()),
        _ => {}
    }
    if let Some(at) = s.strip_prefix("daily@") {
        let (h, m) = at
            .split_once(':')
            .ok_or_else(|| format!("'{s}': use daily@HH:MM"))?;
        let (h, m): (u32, u32) = (
            h.parse().map_err(|_| format!("'{s}': bad hour"))?,
            m.parse().map_err(|_| format!("'{s}': bad minute"))?,
        );
        if h > 23 || m > 59 {
            return Err(format!("'{s}': time out of range"));
        }
        return Ok(format!("*-*-* {h:02}:{m:02}:00"));
    }
    let step = |unit: char, divides: u32| -> Option<Result<u32, String>> {
        let n = s.strip_suffix(unit)?;
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(match n.parse::<u32>() {
            Ok(n) if n > 0 && divides.is_multiple_of(n) => Ok(n),
            _ => Err(format!("'{s}': the step must divide {divides}")),
        })
    };
    if let Some(n) = step('m', 60) {
        let n = n?;
        return Ok(if n == 60 {
            "hourly".into()
        } else {
            format!("*:00/{n}:00")
        });
    }
    if let Some(n) = step('h', 24) {
        let n = n?;
        return Ok(if n == 24 {
            "daily".into()
        } else {
            format!("*-*-* 00/{n}:00:00")
        });
    }
    // An expression as it is: only the characters systemd calendar specs use, and
    // nothing that could end the line in a unit file.
    let ok = s.len() <= 100
        && s.chars().any(|c| c.is_ascii_digit() || c == '*')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *:/,.-~".contains(&b));
    if ok {
        Ok(s.to_string())
    } else {
        Err(format!(
            "'{s}' is not a schedule: use hourly, daily, weekly, daily@HH:MM, <N>m, <N>h \
             or a systemd OnCalendar expression"
        ))
    }
}

/// Fields of an S3 target, checked before they reach a process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFields<'a> {
    pub name: &'a str,
    pub endpoint: &'a str,
    pub bucket: &'a str,
    pub prefix: &'a str,
    pub region: &'a str,
}

pub fn validate_target(t: &TargetFields<'_>) -> Result<(), String> {
    let name_ok = !t.name.is_empty()
        && t.name.len() <= 31
        && t.name.as_bytes()[0].is_ascii_alphanumeric()
        && t.name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !name_ok {
        return Err("target name: lowercase letters, digits and '-', at most 31".into());
    }
    let rest = t
        .endpoint
        .strip_prefix("https://")
        .or_else(|| t.endpoint.strip_prefix("http://"));
    let endpoint_ok = rest.is_some_and(|r| {
        !r.is_empty()
            && r.len() <= 200
            && r.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]/_".contains(&b))
    });
    if !endpoint_ok {
        return Err("endpoint must be an http:// or https:// URL".into());
    }
    // S3 bucket naming rules (the lowest common denominator of the providers).
    let b = t.bucket;
    let bucket_ok = (3..=63).contains(&b.len())
        && b.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.')
        && b.as_bytes()[0].is_ascii_alphanumeric()
        && b.as_bytes()[b.len() - 1].is_ascii_alphanumeric();
    if !bucket_ok {
        return Err("bucket: 3-63 lowercase letters, digits, '.' and '-'".into());
    }
    let p = t.prefix;
    let prefix_ok = p.len() <= 200
        && !p.starts_with('/')
        && !p.ends_with('/')
        && !p.contains("//")
        && !p.split('/').any(|seg| seg == ".." || seg == ".")
        && p.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_./".contains(&c));
    if !prefix_ok {
        return Err(
            "prefix: letters, digits, '-', '_', '.', '/' without leading, trailing or double '/'"
                .into(),
        );
    }
    let region_ok = t.region.len() <= 40
        && t.region
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    if !region_ok {
        return Err("region: letters, digits, '-' and '_'".into());
    }
    Ok(())
}

/// Object key of a dump: `<prefix>/<workspace>/<env>/<service>/<stamp>-<id8>.dump`;
/// the manifest is the same key with `.manifest.json`.
pub fn object_key(
    prefix: &str,
    workspace: &str,
    env: &str,
    service: &str,
    stamp: &str,
    id: &str,
) -> String {
    let short: String = id.chars().filter(|c| *c != '-').take(8).collect();
    let tail = format!("{workspace}/{env}/{service}/{stamp}-{short}.dump");
    if prefix.is_empty() {
        tail
    } else {
        format!("{prefix}/{tail}")
    }
}

pub fn manifest_key(object_key: &str) -> String {
    format!("{object_key}.manifest.json")
}

/// A PostgreSQL identifier in double quotes, any content.
pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A PostgreSQL string literal, any content (standard_conforming_strings on).
pub fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `<db><suffix>` within PostgreSQL's 63-byte identifier limit: the database name is
/// shortened (on a character boundary), the suffix is kept whole.
pub fn side_database(db: &str, suffix: &str) -> String {
    let room = 63usize.saturating_sub(suffix.len());
    let mut cut = db.len().min(room);
    while !db.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{suffix}", &db[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(schema: &str, table: &str, rows: u64) -> TableCount {
        TableCount {
            schema: schema.into(),
            table: table.into(),
            rows,
        }
    }

    #[test]
    fn identical_counts_pass() {
        let a = vec![t("public", "users", 10), t("public", "orders", 0)];
        let mut b = a.clone();
        b.reverse();
        let c = compare_counts(&a, &b);
        assert!(c.passed(), "{c:?}");
        assert_eq!((c.tables, c.matched), (2, 2));
        assert_eq!(c.summary(), "2 of 2 tables match");
    }

    #[test]
    fn differences_are_reported_table_by_table() {
        let want = vec![
            t("public", "users", 10),
            t("public", "orders", 5),
            t("audit", "log", 1),
        ];
        let have = vec![
            t("public", "users", 9),
            t("public", "orders", 5),
            t("public", "new", 3),
        ];
        let c = compare_counts(&want, &have);
        assert!(!c.passed());
        assert_eq!(c.matched, 1);
        assert_eq!(
            c.mismatched,
            vec![Mismatch {
                table: "public.users".into(),
                expected: 10,
                actual: 9
            }]
        );
        assert_eq!(c.missing, vec!["audit.log".to_string()]);
        assert_eq!(c.extra, vec!["public.new".to_string()]);
        let s = c.summary();
        assert!(
            s.contains("public.users: 9 != 10") && s.contains("missing: audit.log"),
            "{s}"
        );
        // The same name in two schemas is two tables.
        let c = compare_counts(&[t("a", "x", 1)], &[t("b", "x", 1)]);
        assert_eq!((c.missing.len(), c.extra.len()), (1, 1));
    }

    #[test]
    fn manifest_totals() {
        let m = Manifest {
            format: MANIFEST_FORMAT,
            kind: "postgres".into(),
            backup_id: "id".into(),
            workspace: "shop".into(),
            environment: "prod".into(),
            service: "postgres".into(),
            image: "docker.io/library/postgres:18-alpine".into(),
            created_at: "2026-12-14T10:00:00Z".into(),
            consistency: "snapshot".into(),
            engine: EngineInfo {
                server_version: "18.1".into(),
                database: "app".into(),
                snapshot: "00000003-00000002-1".into(),
            },
            dump: DumpInfo {
                key: "k".into(),
                format: "pg_dump-custom".into(),
                size: 3,
                sha256: "ab".into(),
            },
            tables: vec![t("public", "a", 2), t("public", "b", 3)],
        };
        assert_eq!(m.total_rows(), 5);
    }

    const DAY: i64 = 86_400;

    #[test]
    fn retention_keeps_the_newest_n() {
        let now = 100 * DAY;
        let taken: Vec<i64> = (0..6).map(|i| now - i * 3600).collect();
        let r = Retention {
            keep_last: 3,
            keep_daily_days: 0,
        };
        assert_eq!(expired(&taken, r, now), vec![3, 4, 5]);
        assert!(expired(&taken, Retention::default(), now).is_empty());
    }

    #[test]
    fn retention_keeps_one_per_day() {
        let now = 100 * DAY + 12 * 3600;
        // Two backups a day for five days; index 0 is the newest.
        let mut taken = Vec::new();
        for d in 0..5 {
            taken.push(now - d * DAY);
            taken.push(now - d * DAY - 3600);
        }
        let r = Retention {
            keep_last: 1,
            keep_daily_days: 3,
        };
        // Kept: newest of today (0), of yesterday (2), of the day before (4).
        assert_eq!(expired(&taken, r, now), vec![1, 3, 5, 6, 7, 8, 9]);
        // keep_last and daily overlap rather than add up.
        let r = Retention {
            keep_last: 2,
            keep_daily_days: 1,
        };
        assert_eq!(expired(&taken, r, now), vec![2, 3, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn retention_never_deletes_the_newest() {
        let now = 100 * DAY;
        // Only old backups, outside the daily window, and keep_last 0.
        let taken = vec![now - 30 * DAY, now - 40 * DAY];
        let r = Retention {
            keep_last: 0,
            keep_daily_days: 7,
        };
        assert_eq!(expired(&taken, r, now), vec![1]);
    }

    #[test]
    fn schedules() {
        assert_eq!(on_calendar("daily").unwrap(), "daily");
        assert_eq!(on_calendar(" hourly ").unwrap(), "hourly");
        assert_eq!(on_calendar("daily@03:30").unwrap(), "*-*-* 03:30:00");
        assert_eq!(on_calendar("15m").unwrap(), "*:00/15:00");
        assert_eq!(on_calendar("60m").unwrap(), "hourly");
        assert_eq!(on_calendar("6h").unwrap(), "*-*-* 00/6:00:00");
        assert_eq!(
            on_calendar("Mon..Fri *-*-* 02:00:00").unwrap(),
            "Mon..Fri *-*-* 02:00:00"
        );
        assert!(on_calendar("7m").is_err());
        assert!(on_calendar("5h").is_err());
        assert!(on_calendar("0m").is_err());
        assert!(on_calendar("daily@25:00").is_err());
        assert!(on_calendar("").is_err());
        assert!(on_calendar("daily\nExecStart=/bin/sh").is_err());
        assert!(on_calendar("whenever").is_err());
    }

    fn fields<'a>(endpoint: &'a str, bucket: &'a str, prefix: &'a str) -> TargetFields<'a> {
        TargetFields {
            name: "main",
            endpoint,
            bucket,
            prefix,
            region: "auto",
        }
    }

    #[test]
    fn target_validation() {
        assert!(
            validate_target(&fields(
                "https://s3.eu-central-1.amazonaws.com",
                "my-bkp",
                ""
            ))
            .is_ok()
        );
        assert!(
            validate_target(&fields(
                "http://10.200.0.1:20543",
                "backups",
                "maurice/prod"
            ))
            .is_ok()
        );
        assert!(validate_target(&fields("ftp://x", "backups", "")).is_err());
        assert!(validate_target(&fields("https://a b", "backups", "")).is_err());
        assert!(validate_target(&fields("https://x\nY", "backups", "")).is_err());
        assert!(validate_target(&fields("https://x", "Backups", "")).is_err());
        assert!(validate_target(&fields("https://x", "ab", "")).is_err());
        assert!(validate_target(&fields("https://x", "backups", "/abs")).is_err());
        assert!(validate_target(&fields("https://x", "backups", "a/../b")).is_err());
        assert!(validate_target(&fields("https://x", "backups", "a//b")).is_err());
        let mut f = fields("https://x", "backups", "");
        f.name = "Main";
        assert!(validate_target(&f).is_err());
        f.name = "main";
        f.region = "us east";
        assert!(validate_target(&f).is_err());
    }

    #[test]
    fn keys_and_identifiers() {
        assert_eq!(
            object_key(
                "",
                "shop",
                "prod",
                "postgres",
                "20261214T100000Z",
                "0193a5f0-1234-7000"
            ),
            "shop/prod/postgres/20261214T100000Z-0193a5f0.dump"
        );
        let k = object_key("bk/maurice", "shop", "prod", "pg", "S", "abcdef0123");
        assert_eq!(k, "bk/maurice/shop/prod/pg/S-abcdef01.dump");
        assert_eq!(manifest_key(&k), format!("{k}.manifest.json"));
        assert_eq!(quote_ident(r#"we"ird"#), r#""we""ird""#);
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(side_database("app", "__restore_abc"), "app__restore_abc");
        let long = "d".repeat(70);
        let s = side_database(&long, "__pre_0123abcd");
        assert_eq!(s.len(), 63);
        assert!(s.ends_with("__pre_0123abcd"));
        // Multi-byte names are cut on a character boundary.
        let s = side_database(&"é".repeat(40), "__x");
        assert!(s.len() <= 63 && s.ends_with("__x"));
    }
}
