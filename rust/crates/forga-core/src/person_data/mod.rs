//! Person data registry (Nest `PersonDataRegistry` + `describePerson` on `ExportSource`).
//!
//! Modules register handlers at startup. Access reports collect [`describe_person`] sections; erasure
//! check/execute and complete anonymisation go through [`erasure`] / [`erase`] / [`anonymize`].

mod core_handler;
mod describe;
mod erasure_ctx;
mod types;

pub use core_handler::register_core;
pub use describe::{create_describe_context, format_report_day, DescribeContext, Language};
pub use erasure_ctx::{erasure_context, restriction_end, ErasureContext, RetentionHold};
pub use types::{
    AnonymizeContext, ErasureArea, ErasureAreaInput, ErasureOutcome, LocalizedText, PersonDataBlock,
    PersonDataRecords, PersonDataSection, PersonName, ANONYMIZED_NAME,
};

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use sqlx::{PgPool, Row};

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type DescribeFn = Arc<dyn Fn(PgPool, String, DescribeContext) -> BoxFut<'static, Result<Vec<PersonDataSection>, sqlx::Error>> + Send + Sync>;
type ErasureFn = Arc<dyn Fn(PgPool, String, ErasureContext) -> BoxFut<'static, Result<Vec<ErasureAreaInput>, sqlx::Error>> + Send + Sync>;
type EraseFn = Arc<dyn Fn(PgPool, String, Vec<ErasureArea>, AnonymizeContext) -> BoxFut<'static, Result<(), sqlx::Error>> + Send + Sync>;
type AnonymizeFn = Arc<dyn Fn(PgPool, Vec<String>, AnonymizeContext) -> BoxFut<'static, Result<(), sqlx::Error>> + Send + Sync>;

struct Handler {
    module: &'static str,
    describe: Option<DescribeFn>,
    erasure: Option<ErasureFn>,
    erase: Option<EraseFn>,
    anonymize: Option<AnonymizeFn>,
}

fn handlers() -> &'static RwLock<BTreeMap<&'static str, Handler>> {
    static HANDLERS: OnceLock<RwLock<BTreeMap<&'static str, Handler>>> = OnceLock::new();
    HANDLERS.get_or_init(Default::default)
}

/// Registration builder (Nest `PersonDataRegistry.register` + `ExportSource.describePerson`).
pub struct HandlerRegistration {
    module: &'static str,
    describe: Option<DescribeFn>,
    erasure: Option<ErasureFn>,
    erase: Option<EraseFn>,
    anonymize: Option<AnonymizeFn>,
}

impl HandlerRegistration {
    pub fn new(module: &'static str) -> Self {
        Self { module, describe: None, erasure: None, erase: None, anonymize: None }
    }

    pub fn describe<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, String, DescribeContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<PersonDataSection>, sqlx::Error>> + Send + 'static,
    {
        self.describe = Some(Arc::new(move |pool, person_id, ctx| Box::pin(f(pool, person_id, ctx))));
        self
    }

    pub fn erasure<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, String, ErasureContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<ErasureAreaInput>, sqlx::Error>> + Send + 'static,
    {
        self.erasure = Some(Arc::new(move |pool, person_id, ctx| Box::pin(f(pool, person_id, ctx))));
        self
    }

    pub fn erase<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, String, Vec<ErasureArea>, AnonymizeContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), sqlx::Error>> + Send + 'static,
    {
        self.erase = Some(Arc::new(move |pool, person_id, areas, ctx| Box::pin(f(pool, person_id, areas, ctx))));
        self
    }

    pub fn anonymize<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, Vec<String>, AnonymizeContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), sqlx::Error>> + Send + 'static,
    {
        self.anonymize = Some(Arc::new(move |pool, person_ids, ctx| Box::pin(f(pool, person_ids, ctx))));
        self
    }

    pub fn finish(self) {
        if let Ok(mut map) = handlers().write() {
            if map.contains_key(self.module) {
                return;
            }
            map.insert(
                self.module,
                Handler {
                    module: self.module,
                    describe: self.describe,
                    erasure: self.erasure,
                    erase: self.erase,
                    anonymize: self.anonymize,
                },
            );
        }
    }
}

/// Registers a module handler. Idempotent per module id.
pub fn register(module: &'static str) -> HandlerRegistration {
    HandlerRegistration::new(module)
}

fn rank(module: &str) -> u8 {
    match module {
        "masterdata" => 0,
        "core" => 2,
        _ => 1,
    }
}

fn describe_order(map: &BTreeMap<&'static str, Handler>) -> Vec<&'static str> {
    let mut modules: Vec<_> = map.keys().copied().filter(|m| *m != "core").collect();
    modules.sort();
    if map.contains_key("core") {
        modules.push("core");
    }
    modules
}

/// Collects readable sections from every registered `describePerson` handler.
pub async fn describe_person(pool: &PgPool, person_id: &str, ctx: &DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let snapshot: Vec<(Option<DescribeFn>, &'static str)> = {
        let map = handlers().read().unwrap_or_else(|e| e.into_inner());
        describe_order(&map)
            .into_iter()
            .filter_map(|m| map.get(m).map(|h| (h.describe.clone(), h.module)))
            .collect()
    };
    let mut sections = Vec::new();
    for (describe, _) in snapshot {
        let Some(describe) = describe else { continue };
        let part = describe(pool.clone(), person_id.to_string(), ctx.clone()).await?;
        sections.extend(part.into_iter().filter(|s| !s.blocks.is_empty()));
    }
    Ok(sections)
}

/// Erasure check of all modules (masterdata first, core last).
pub async fn erasure(pool: &PgPool, person_id: &str, ctx: &ErasureContext) -> Result<Vec<ErasureArea>, sqlx::Error> {
    let snapshot: Vec<(Option<ErasureFn>, &'static str)> = {
        let map = handlers().read().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<_> = map.values().map(|h| (h.erasure.clone(), h.module)).collect();
        items.sort_by_key(|(_, m)| rank(m));
        items
    };
    let mut areas = Vec::new();
    for (erasure, module) in snapshot {
        let Some(erasure) = erasure else { continue };
        for input in erasure(pool.clone(), person_id.to_string(), ctx.clone()).await? {
            areas.push(input.into_area(module));
        }
    }
    areas.sort_by_key(|a| rank(&a.module));
    Ok(areas)
}

/// Deletes or anonymises what the check allows; replaces names when an `identity` area was erased.
pub async fn erase(pool: &PgPool, person_id: &str, ctx: &ErasureContext) -> Result<Vec<ErasureArea>, sqlx::Error> {
    let names = anonymize_context(pool, &[person_id.to_string()]).await?;
    let snapshot: Vec<(Option<ErasureFn>, Option<EraseFn>, &'static str)> = {
        let map = handlers().read().unwrap_or_else(|e| e.into_inner());
        map.values()
            .map(|h| (h.erasure.clone(), h.erase.clone(), h.module))
            .collect()
    };
    let mut done = Vec::new();
    let mut identity = false;
    for (erasure, erase, module) in snapshot {
        let Some(erasure) = erasure else { continue };
        let inputs = erasure(pool.clone(), person_id.to_string(), ctx.clone()).await?;
        let actionable: Vec<_> = inputs.into_iter().filter(|a| a.outcome != ErasureOutcome::Keep).collect();
        if actionable.is_empty() {
            continue;
        }
        identity |= actionable.iter().any(|a| a.identity);
        let rows: Vec<ErasureArea> = actionable.into_iter().map(|a| a.into_area(module)).collect();
        if let Some(erase) = erase {
            erase(pool.clone(), person_id.to_string(), rows.clone(), names.clone()).await?;
        }
        done.extend(rows);
    }
    if identity {
        let _ = replace_names(pool, &names.names).await?;
    }
    Ok(done)
}

/// Complete anonymisation in all modules; `except` leaves out the calling module (masterdata).
pub async fn anonymize(pool: &PgPool, person_ids: &[String], except: Option<&str>) -> Result<(), sqlx::Error> {
    if person_ids.is_empty() {
        return Ok(());
    }
    let ctx = anonymize_context(pool, person_ids).await?;
    let snapshot: Vec<Option<AnonymizeFn>> = {
        let map = handlers().read().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|h| except != Some(h.module))
            .map(|h| h.anonymize.clone())
            .collect()
    };
    for anonymize in snapshot.into_iter().flatten() {
        anonymize(pool.clone(), person_ids.to_vec(), ctx.clone()).await?;
    }
    let _ = replace_names(pool, &ctx.names).await?;
    Ok(())
}

/// Names of the persons and their accounts that no other person/account shares (Nest `context`).
pub async fn anonymize_context(pool: &PgPool, person_ids: &[String]) -> Result<AnonymizeContext, sqlx::Error> {
    let persons_rows = sqlx::query(
        r#"select id::text as id, first_name, last_name from masterdata.person where id::text = any($1)"#,
    )
    .bind(person_ids)
    .fetch_all(pool)
    .await?;
    let persons: Vec<PersonName> = persons_rows
        .iter()
        .map(|r| PersonName {
            id: r.get("id"),
            first_name: r.get("first_name"),
            last_name: r.get("last_name"),
        })
        .collect();
    let users = sqlx::query(r#"select id::text as id, display_name from core."user" where person_id = any($1)"#)
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    let user_ids: Vec<String> = users.iter().map(|r| r.get::<String, _>("id")).collect();
    let mut candidates = std::collections::HashSet::new();
    for p in &persons {
        candidates.insert(format!("{} {}", p.first_name, p.last_name).trim().to_string());
        candidates.insert(format!("{}, {}", p.last_name, p.first_name).trim().to_string());
    }
    for u in &users {
        candidates.insert(u.get::<String, _>("display_name").trim().to_string());
    }
    let others = sqlx::query(r#"select first_name, last_name from masterdata.person where id::text <> all($1)"#)
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    let mut taken = std::collections::HashSet::new();
    for p in &others {
        let first: String = p.get("first_name");
        let last: String = p.get("last_name");
        taken.insert(format!("{first} {last}").trim().to_string());
        taken.insert(format!("{last}, {first}").trim().to_string());
    }
    let candidate_list: Vec<String> = candidates.iter().cloned().collect();
    if !candidate_list.is_empty() {
        let other_users = sqlx::query(
            r#"select display_name from core."user"
               where display_name = any($1)
                 and (person_id is null or person_id <> all($2))"#,
        )
        .bind(&candidate_list)
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
        for u in other_users {
            taken.insert(u.get::<String, _>("display_name").trim().to_string());
        }
    }
    let names: Vec<String> = candidates
        .into_iter()
        .filter(|n| {
            !taken.contains(n)
                && n != ANONYMIZED_NAME
                && n.chars().any(|c| c.is_whitespace() || c == ',')
                && n.chars().filter(|c| !c.is_whitespace() && *c != ',' && *c != '.').count() >= 4
                && n.chars().all(|c| c.is_alphabetic() || c.is_whitespace() || matches!(c, '.' | ',' | '\'' | '-'))
        })
        .collect();
    Ok(AnonymizeContext { names, persons, user_ids })
}

/// Replaces distinctive names in text/JSON columns of known schemas with "N. N.".
pub async fn replace_names(pool: &PgPool, names: &[String]) -> Result<u64, sqlx::Error> {
    if names.is_empty() {
        return Ok(0);
    }
    let schemas = sqlx::query_scalar::<_, String>(
        r#"select nspname from pg_namespace
           where nspname in ('core','masterdata','privacy','incidents','training','equipment','clothing',
             'compensation','promotions','cost_recovery','duty_officer','respiratory_protection','mp_feuer',
             'backup','info_terminal','personal')"#,
    )
    .fetch_all(pool)
    .await?;
    if schemas.is_empty() {
        return Ok(0);
    }
    let columns = sqlx::query(
        r#"select c.table_schema, c.table_name, c.column_name, c.data_type
           from information_schema.columns c
           join information_schema.tables t
             on t.table_schema = c.table_schema and t.table_name = c.table_name and t.table_type = 'BASE TABLE'
           where c.table_schema = any($1)
             and c.data_type in ('text', 'character varying', 'json', 'jsonb')"#,
    )
    .bind(&schemas)
    .fetch_all(pool)
    .await?;
    let mut changed = 0u64;
    for col in columns {
        let schema: String = col.get("table_schema");
        let table: String = col.get("table_name");
        let column: String = col.get("column_name");
        let data_type: String = col.get("data_type");
        let json = data_type == "json" || data_type == "jsonb";
        let value_expr = if json {
            format!("\"{column}\"::text")
        } else {
            format!("\"{column}\"")
        };
        let mut set_expr = value_expr.clone();
        for i in 1..=names.len() {
            set_expr = format!("replace({set_expr}, ${i}, '{ANONYMIZED_NAME}')");
        }
        let set = if json {
            format!("({set_expr})::{data_type}")
        } else {
            set_expr
        };
        let where_sql = (1..=names.len())
            .map(|i| format!("strpos({value_expr}, ${i}) > 0"))
            .collect::<Vec<_>>()
            .join(" or ");
        let sql = format!("update \"{schema}\".\"{table}\" set \"{column}\" = {set} where {where_sql}");
        let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
        for n in names {
            q = q.bind(n);
        }
        match q.execute(pool).await {
            Ok(r) => changed += r.rows_affected(),
            Err(error) => tracing::warn!(%schema, %table, %column, ?error, "replace_names skipped column"),
        }
    }
    if changed > 0 {
        tracing::info!(changed, "Replaced names of anonymised persons in text/JSON fields");
    }
    Ok(changed)
}

/// Registered module ids (for STATUS / diagnostics).
pub fn registered_modules() -> Vec<&'static str> {
    handlers()
        .read()
        .map(|m| m.keys().copied().collect())
        .unwrap_or_default()
}
