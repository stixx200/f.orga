//! PostgreSQL client tools and dump TOC helpers (Nest `pg-tools.ts` / `database.ts`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};

use crate::format::BackupError;

const COUNT_SQL: &str = r#"select json_build_object(
  'persons', case when to_regclass('masterdata.person') is not null then (xpath('/row/c/text()', query_to_xml('select count(*) as c from masterdata.person', false, true, '')))[1]::text::bigint end,
  'incidents', case when to_regclass('incidents.incident') is not null then (xpath('/row/c/text()', query_to_xml('select count(*) as c from incidents.incident', false, true, '')))[1]::text::bigint end,
  'reports', case when to_regclass('incidents.report') is not null then (xpath('/row/c/text()', query_to_xml('select count(*) as c from incidents.report', false, true, '')))[1]::text::bigint end,
  'sessions', case when to_regclass('training.session') is not null then (xpath('/row/c/text()', query_to_xml('select count(*) as c from training.session', false, true, '')))[1]::text::bigint end
)::text as counts"#;

const ALLOWED_KINDS: &[&str] = &[
    "TABLE DATA",
    "FK CONSTRAINT",
    "SEQUENCE OWNED BY",
    "SEQUENCE SET",
    "SEQUENCE",
    "CONSTRAINT",
    "DEFAULT",
    "SCHEMA",
    "TABLE",
    "INDEX",
    "COMMENT",
];

/// Is a PostgreSQL client tool available (`FORGA_PG_BIN` folder or `PATH`)?
pub async fn pg_tool(name: &str) -> Option<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    if let Ok(bin) = std::env::var("FORGA_PG_BIN") {
        if !bin.trim().is_empty() {
            folders.push(PathBuf::from(bin.trim()));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        folders.extend(std::env::split_paths(&path));
    }
    for folder in folders {
        let candidate = folder.join(name);
        if tokio::fs::metadata(&candidate).await.is_ok_and(|m| m.is_file()) {
            return Some(candidate);
        }
    }
    None
}

pub fn major_version(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

pub struct PgEnv {
    pub host: String,
    pub port: String,
    pub user: String,
    pub password: String,
    pub database: String,
    pub sslmode: Option<String>,
}

impl PgEnv {
    /// Parses `postgres://user:pass@host:port/db?sslmode=…` without extra crates.
    pub fn from_url(database_url: &str) -> Result<Self, BackupError> {
        let url = database_url.trim();
        let rest = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .ok_or_else(|| BackupError::coded("backup.noDatabaseUrl"))?;
        let (auth_host, path_query) = rest
            .split_once('/')
            .ok_or_else(|| BackupError::coded("backup.noDatabaseUrl"))?;
        let (userinfo, hostport) = match auth_host.rsplit_once('@') {
            Some((u, h)) => (u, h),
            None => ("", auth_host),
        };
        let (user, password) = match userinfo.split_once(':') {
            Some((u, p)) => (decode(u), decode(p)),
            None if !userinfo.is_empty() => (decode(userinfo), String::new()),
            _ => (String::new(), String::new()),
        };
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            let (host, rest) = h.split_once(']').unwrap_or((h, ""));
            let port = rest.strip_prefix(':').unwrap_or("5432");
            (host.to_string(), port.to_string())
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.to_string()),
                _ => (hostport.to_string(), "5432".into()),
            }
        };
        let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
        let database = if path.is_empty() { "postgres" } else { path };
        let sslmode = query.split('&').find_map(|p| p.strip_prefix("sslmode=").map(str::to_string));
        Ok(Self {
            host: if host.is_empty() { "localhost".into() } else { host },
            port,
            user,
            password,
            database: decode(database),
            sslmode,
        })
    }

    fn apply(&self, cmd: &mut Command, database: &str) {
        cmd.env("PGHOST", &self.host);
        cmd.env("PGPORT", &self.port);
        cmd.env("PGUSER", &self.user);
        cmd.env("PGPASSWORD", &self.password);
        cmd.env("PGDATABASE", database);
        if let Some(ssl) = &self.sslmode {
            cmd.env("PGSSLMODE", ssl);
        }
    }
}

fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((a << 4) | b);
                i += 3;
                continue;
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

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub async fn client_version() -> Option<String> {
    let path = pg_tool("pg_dump").await?;
    let output = Command::new(path).arg("--version").output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    version_from(&text)
}

pub async fn server_version(pool: &PgPool) -> Option<String> {
    let version: String = sqlx::query_scalar("show server_version").fetch_one(pool).await.ok()?;
    version_from(&version)
}

fn version_from(text: &str) -> Option<String> {
    let mut start = None;
    for (i, c) in text.char_indices() {
        if c.is_ascii_digit() {
            start = Some(i);
            break;
        }
    }
    let start = start?;
    let rest = &text[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let v = &rest[..end];
    if v.is_empty() {
        None
    } else {
        // Nest captures `(\d+(?:\.\d+)?)` — keep major.minor if present.
        let parts: Vec<_> = v.split('.').take(2).collect();
        Some(parts.join("."))
    }
}

pub async fn can_create_database(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, bool>("select rolcreatedb or rolsuper from pg_roles where rolname = current_user")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
}

pub async fn current_counts(pool: &PgPool) -> Result<Value, BackupError> {
    let json: String = sqlx::query_scalar(COUNT_SQL)
        .fetch_one(pool)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;
    parse_counts(&json)
}

pub fn parse_counts(json: &str) -> Result<Value, BackupError> {
    let parsed: Value = serde_json::from_str(if json.is_empty() { "{}" } else { json })
        .map_err(|_| BackupError::corrupt("counts"))?;
    Ok(serde_json::json!({
        "persons": parsed.get("persons").cloned().unwrap_or(Value::Null),
        "incidents": parsed.get("incidents").cloned().unwrap_or(Value::Null),
        "reports": parsed.get("reports").cloned().unwrap_or(Value::Null),
        "sessions": parsed.get("sessions").cloned().unwrap_or(Value::Null),
    }))
}

/// Normalizes manifest / restored count objects to the Nest `parseCounts` shape for comparison.
pub fn normalize_counts(value: &Value) -> Value {
    serde_json::json!({
        "persons": value.get("persons").cloned().unwrap_or(Value::Null),
        "incidents": value.get("incidents").cloned().unwrap_or(Value::Null),
        "reports": value.get("reports").cloned().unwrap_or(Value::Null),
        "sessions": value.get("sessions").cloned().unwrap_or(Value::Null),
    })
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Database names created by the module: `<db>_<kind>_<yyyymmdd_hhmmss>` (Nest `stampedDatabase`).
pub fn stamped_database(database: &str, kind: &str, at: DateTime<Utc>) -> String {
    let stamp = at.format("%Y%m%d_%H%M%S").to_string();
    let name = format!("{database}_{kind}_{stamp}");
    name.chars().take(63).collect()
}

/// Runs SQL statements one by one via `psql` (Nest `PgTools.sql`), e.g. `CREATE DATABASE`.
pub async fn run_sql(env: &PgEnv, database: &str, statements: &[&str], code: &str) -> Result<String, BackupError> {
    let path = pg_tool("psql")
        .await
        .ok_or_else(|| BackupError::coded("backup.toolsMissing"))?;
    let mut cmd = Command::new(path);
    cmd.arg("-X")
        .arg("-q")
        .arg("-A")
        .arg("-t")
        .arg("-v")
        .arg("ON_ERROR_STOP=1");
    for statement in statements {
        cmd.arg("-c").arg(statement);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    env.apply(&mut cmd, database);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BackupError::coded("backup.toolsMissing")
        } else {
            BackupError::new(code, Some(e.to_string()))
        }
    })?;
    let out = wait_tool(child, code).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Counts central tables in another database (Nest restore-test COUNT_SQL).
pub async fn counts_on(env: &PgEnv, database: &str, code: &str) -> Result<Value, BackupError> {
    let json = run_sql(env, database, &[COUNT_SQL], code).await?;
    parse_counts(&json)
}

pub struct Spawned {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
}

pub async fn spawn_tool(env: &PgEnv, tool: &str, args: &[&str], database: &str) -> Result<Spawned, BackupError> {
    let path = pg_tool(tool)
        .await
        .ok_or_else(|| BackupError::coded("backup.toolsMissing"))?;
    let mut cmd = Command::new(path);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    env.apply(&mut cmd, database);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BackupError::coded("backup.toolsMissing")
        } else {
            BackupError::new("backup.toolFailed", Some(e.to_string()))
        }
    })?;
    let stdin = child.stdin.take();
    Ok(Spawned { child, stdin })
}

pub async fn wait_tool(mut child: Child, code: &str) -> Result<Vec<u8>, BackupError> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut out = Vec::new();
        if let Some(mut s) = stdout {
            let _ = tokio::io::copy(&mut s, &mut out).await;
        }
        out
    });
    let stderr_task = tokio::spawn(async move {
        let mut err = Vec::new();
        if let Some(mut s) = stderr {
            let _ = tokio::io::copy(&mut s, &mut err).await;
        }
        err
    });
    let status = child
        .wait()
        .await
        .map_err(|e| BackupError::new(code, Some(e.to_string())))?;
    let out = stdout_task.await.unwrap_or_default();
    let err = stderr_task.await.unwrap_or_default();
    if status.success() {
        Ok(out)
    } else {
        let detail = String::from_utf8_lossy(&err);
        let detail = detail.trim();
        let detail = if detail.is_empty() {
            format!("exit code {}", status.code().unwrap_or(-1))
        } else if detail.len() > 4096 {
            detail[detail.len() - 4096..].to_string()
        } else {
            detail.to_string()
        };
        tracing::warn!(code, detail = %detail, "PostgreSQL tool failed");
        Err(BackupError::new(code, Some(detail)))
    }
}

pub async fn write_stdin(stdin: &mut ChildStdin, chunk: &[u8], tolerate_early_exit: bool) -> Result<(), BackupError> {
    match stdin.write_all(chunk).await {
        Ok(()) => Ok(()),
        Err(_) if tolerate_early_exit => Ok(()),
        Err(e) => Err(BackupError::new("backup.dumpUnreadable", Some(e.to_string()))),
    }
}

pub fn forbidden_entries(output: &str) -> Vec<String> {
    let mut forbidden = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() || line.starts_with(';') {
            continue;
        }
        let trimmed = line.trim();
        // Nest: /^\d+; \d+ \d+ (.+)$/
        let digits = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
        let rest = {
            let parts: Vec<_> = trimmed.splitn(2, "; ").collect();
            let mut it = parts.get(1).map(|p| p.splitn(3, ' ')).into_iter().flatten();
            let (first, second, rest) = (it.next(), it.next(), it.next());
            match (parts.len() == 2 && digits(parts[0]), first, second, rest) {
                (true, Some(a), Some(b), Some(rest)) if digits(a) && digits(b) && !rest.is_empty() => rest,
                _ => {
                    forbidden.push(trimmed.to_string());
                    if forbidden.len() >= 20 {
                        break;
                    }
                    continue;
                }
            }
        };
        let kind = ALLOWED_KINDS.iter().find(|k| rest.starts_with(&format!("{} ", k)));
        let Some(kind) = kind else {
            forbidden.push(trimmed.to_string());
            if forbidden.len() >= 20 {
                break;
            }
            continue;
        };
        let after = &rest[kind.len() + 1..];
        let name = if *kind == "SCHEMA" {
            after.split_whitespace().nth(1)
        } else {
            after.split_whitespace().next()
        };
        let ok = name.is_some_and(|n| {
            !n.starts_with("pg_")
                && n != "information_schema"
                && n.starts_with(|c: char| c.is_ascii_lowercase())
                && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        });
        if !ok {
            forbidden.push(trimmed.to_string());
        }
        if forbidden.len() >= 20 {
            break;
        }
    }
    forbidden
}

pub fn summarize_list(output: &str) -> (i64, i64) {
    let lines: Vec<&str> = output
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with(';'))
        .collect();
    let mut schemas: HashSet<String> = HashSet::new();
    for line in &lines {
        if let Some(idx) = line.find(" SCHEMA - ") {
            if let Some(name) = line[idx + " SCHEMA - ".len()..].split_whitespace().next() {
                schemas.insert(name.to_string());
            }
        }
        // /^\d+; \d+ \d+ \S+ (\S+) /
        let parts: Vec<_> = line.splitn(2, "; ").collect();
        if parts.len() == 2 {
            let mut it = parts[1].split_whitespace();
            let _a = it.next();
            let _b = it.next();
            let _kind = it.next();
            if let Some(schema) = it.next() {
                if schema != "-" {
                    schemas.insert(schema.to_string());
                }
            }
        }
    }
    (lines.len() as i64, schemas.len() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_database_url() {
        let env = PgEnv::from_url("postgres://forga:s%40cret@db:5433/forga?sslmode=disable").unwrap();
        assert_eq!(env.host, "db");
        assert_eq!(env.port, "5433");
        assert_eq!(env.user, "forga");
        assert_eq!(env.password, "s@cret");
        assert_eq!(env.database, "forga");
        assert_eq!(env.sslmode.as_deref(), Some("disable"));
    }

    const LIST: &str = ";\n; Archive created at 2026-10-29 17:00:00 UTC\n\
6; 2615 4168061 SCHEMA - core forga\n\
245; 1259 4168180 SEQUENCE core privacy_notice_version_seq forga\n\
4535; 0 0 SEQUENCE OWNED BY core privacy_notice_version_seq forga\n\
231; 1259 4168053 SEQUENCE public forga_migrations_id_seq forga\n\
3689; 2604 4168184 DEFAULT core privacy_notice version forga\n\
300; 1259 4168070 TABLE core user forga\n\
4400; 0 4168070 TABLE DATA core user forga\n\
4538; 0 0 SEQUENCE SET core privacy_notice_version_seq forga\n\
4000; 2606 4168300 CONSTRAINT core user user_pkey forga\n\
4100; 1259 4168400 INDEX core session_expires_at_index forga\n\
4200; 2606 4168500 FK CONSTRAINT core role_assignment role_assignment_user_id_foreign forga\n";

    #[test]
    fn accepts_the_table_of_contents_of_a_dump_of_forga() {
        assert!(forbidden_entries(LIST).is_empty());
    }

    #[test]
    fn refuses_functions_triggers_extensions_privileges_and_system_schemas() {
        let evil = [
            "500; 1255 4169000 FUNCTION public run(text) forga",
            "501; 2620 4169001 TRIGGER core user audit forga",
            "502; 3079 4169002 EXTENSION - plpython3u",
            "503; 0 0 ACL core TABLE user forga",
            "504; 3466 4169003 EVENT TRIGGER - takeover forga",
            "505; 2615 4169004 SCHEMA - pg_temp_9 forga",
            "506; 1259 4169005 TABLE pg_catalog pg_authid forga",
        ];
        assert_eq!(forbidden_entries(&format!("{LIST}{}\n", evil.join("\n"))), evil);
        // Lines that are no entry of the table of contents at all are refused as well.
        assert_eq!(forbidden_entries("abc; 1 2 TABLE DATA core user forga\n"), ["abc; 1 2 TABLE DATA core user forga"]);
    }

    /// A tool that reads only the beginning of its input and ends, like `pg_restore --list` after the table of contents.
    async fn early_exit() -> tokio::process::Child {
        use std::process::Stdio;
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "head -c 1 > /dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // Give the tool the byte it reads, then wait until it has ended.
        tokio::io::AsyncWriteExt::write_all(&mut stdin, b"x").await.unwrap();
        child.wait().await.unwrap();
        child.stdin = Some(stdin);
        child
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drops_the_rest_when_the_tool_ends_early_and_that_is_tolerated() {
        let mut child = early_exit().await;
        let mut stdin = child.stdin.take().unwrap();
        let chunk = vec![1u8; 1024 * 1024];
        for _ in 0..64 {
            write_stdin(&mut stdin, &chunk, true).await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fails_when_the_tool_ends_early_and_that_is_not_tolerated() {
        let mut child = early_exit().await;
        let mut stdin = child.stdin.take().unwrap();
        let chunk = vec![1u8; 1024 * 1024];
        let mut failed = false;
        for _ in 0..64 {
            if write_stdin(&mut stdin, &chunk, false).await.is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed);
    }
}
