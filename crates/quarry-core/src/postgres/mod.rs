// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Krishna <https://github.com/thekodeking/quarry>

mod dump;
mod logs;
mod monitor;
mod objects;
mod url;

pub use url::split_password;

use crate::driver::{Driver, Field};
use crate::edits::PendingChanges;
use crate::schema::{
    ColumnSchema, ColumnType, ForeignKeyRef, SchemaCatalog, TableInfo, TableSchema, EAGER_SCHEMAS,
};
use crate::session::{
    is_mutation, is_read, tx_verb, DatabaseSession, DbError, QueryChunk, QueryResult, TxState,
    TxVerb,
};
use crate::value::DbValue;
use crate::RowBuffer;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_postgres::types::Type;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

pub struct PostgresDriver;
pub static DRIVER: PostgresDriver = PostgresDriver;

const fn field(
    label: &'static str,
    placeholder: &'static str,
    secret: bool,
    row: u8,
    width: Option<f32>,
) -> Field {
    Field {
        label,
        placeholder,
        secret,
        row,
        width,
    }
}

#[async_trait]
impl Driver for PostgresDriver {
    fn id(&self) -> &'static str {
        "postgres"
    }

    fn name(&self) -> &'static str {
        "PostgreSQL"
    }

    fn sample(&self) -> &'static str {
        "postgres://postgres@localhost:5432/postgres"
    }

    fn recognizes(&self, conn: &str) -> bool {
        conn.starts_with("postgres://")
            || conn.starts_with("postgresql://")
            || conn.contains("host=")
    }

    fn fields(&self) -> &'static [Field] {
        const FIELDS: [Field; 5] = [
            field("Host", "localhost", false, 0, None),
            field("Port", "5432", false, 0, Some(120.0)),
            field("User", "postgres", false, 1, None),
            field("Password", "", true, 1, None),
            field("Database", "postgres", false, 2, None),
        ];
        &FIELDS
    }

    fn split(&self, conn: &str) -> Vec<String> {
        crate::conn_url::parse(conn, &url::SCHEMES)
            .map_or_else(|| url::parse_kv(conn), |(f, _)| f)
            .to_vec()
    }

    fn join(&self, values: &[String], previous: &str) -> String {
        let query = crate::conn_url::parse(previous, &url::SCHEMES)
            .map(|(_, q)| q)
            .unwrap_or_default();
        let fields: crate::conn_url::UrlFields =
            std::array::from_fn(|i| values.get(i).cloned().unwrap_or_default());
        crate::conn_url::build("postgres", &fields, &query)
    }

    fn take_secret(&self, conn: &str) -> (String, Option<String>) {
        url::split_password(conn)
    }

    fn put_secret(&self, conn: &str, secret: &str) -> String {
        url::insert_password(conn, secret)
    }

    /// `host:port/db`, without user or password
    fn display_address(&self, conn: &str) -> String {
        let [host, port, _, _, db] = <[String; 5]>::try_from(self.split(conn)).unwrap_or_default();
        let host = if host.is_empty() {
            "localhost".to_string()
        } else {
            host
        };
        let mut out = if port.is_empty() {
            host
        } else {
            format!("{host}:{port}")
        };
        if !db.is_empty() {
            out += &format!("/{db}");
        }
        out
    }

    fn tunnel_target(&self, conn: &str) -> Option<(String, u16)> {
        Some(url::target(conn))
    }

    fn through_tunnel(&self, conn: &str, local_port: u16) -> String {
        url::retarget(conn, local_port)
    }

    async fn connect(
        &self,
        conn: &str,
        read_only: bool,
    ) -> Result<Arc<dyn DatabaseSession>, DbError> {
        Ok(Arc::new(PostgresSession::connect(conn, read_only).await?))
    }
}

pub struct PostgresSession {
    client: Arc<Client>,
    /// What we connected with (through the SSH tunnel, if any), for client tools like pg_dump
    url: String,
    read_only: bool,
    database_name: String,
    tx: TxState,
    type_cache: std::sync::Mutex<std::collections::HashMap<String, Vec<Type>>>,
}

fn make_tls_connector() -> tokio_postgres_rustls::MakeRustlsConnect {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("valid TLS protocol versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
    tokio_postgres_rustls::MakeRustlsConnect::new(tls_config)
}

impl PostgresSession {
    pub async fn connect(connection_str: &str, read_only: bool) -> Result<Self, DbError> {
        let cfg: tokio_postgres::Config = connection_str
            .parse()
            .map_err(|e| DbError::ConnectionFailed(pg_message(&e)))?;
        let ssl_required =
            connection_str.contains("sslmode=require") || connection_str.contains("sslmode=verify");
        let client = match connect_client(&cfg, ssl_required).await {
            Ok(c) => c,
            Err(e) => {
                let e = most_telling_error(&cfg, ssl_required, e).await;
                return Err(DbError::ConnectionFailed(pg_message(&e)));
            }
        };

        // Extract database name if available
        let database_name = client
            .query_one("SELECT current_database()", &[])
            .await
            .map(|row| row.get::<_, String>(0))
            .unwrap_or_else(|_| "postgres".to_string());

        if read_only {
            let _ = client
                .batch_execute("SET default_transaction_read_only = TRUE;")
                .await;
        }

        Ok(Self {
            client: Arc::new(client),
            url: connection_str.to_string(),
            read_only,
            database_name,
            tx: TxState::default(),
            type_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn database_name(&self) -> &str {
        &self.database_name
    }
}

/// Keeps Postgres' error position (1-based character in the statement) so the editor can point at it; see `session::error_position`
fn statement_err(e: tokio_postgres::Error) -> DbError {
    use tokio_postgres::error::ErrorPosition;
    match e.as_db_error().and_then(|d| d.position()) {
        Some(ErrorPosition::Original(at)) => {
            DbError::SqlError(format!("{} (at character {at})", pg_message(&e)))
        }
        _ => DbError::SqlError(pg_message(&e)),
    }
}

/// tokio-postgres prints server errors as a bare "db error"; the server's message, detail and hint are what help
/// Connects over TLS, falling back to plain TCP unless the URL demands SSL
async fn connect_client(
    cfg: &tokio_postgres::Config,
    ssl_required: bool,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    match cfg.connect(make_tls_connector()).await {
        Ok((client, connection)) => {
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    tracing::error!("PostgreSQL connection error: {}", e);
                }
            });
            Ok(client)
        }
        Err(e) if ssl_required => Err(e),
        Err(e) => {
            tracing::debug!("TLS connection attempt failed ({e}), falling back to NoTls");
            let (client, connection) = cfg.connect(NoTls).await?;
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    tracing::error!("PostgreSQL connection error: {}", e);
                }
            });
            Ok(client)
        }
    }
}

/// tokio-postgres tries every address a host resolves to and reports only the last failure, so
/// `localhost` with a wrong password on 127.0.0.1 surfaces as "connection refused" from ::1.
/// Retry each address alone and prefer an error from a server that actually answered.
async fn most_telling_error(
    cfg: &tokio_postgres::Config,
    ssl_required: bool,
    err: tokio_postgres::Error,
) -> tokio_postgres::Error {
    let [tokio_postgres::config::Host::Tcp(host)] = cfg.get_hosts() else {
        return err;
    };
    if !is_unreachable(&err) || !cfg.get_hostaddrs().is_empty() {
        return err;
    }
    let port = cfg.get_ports().first().copied().unwrap_or(5432);
    let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await else {
        return err;
    };
    for addr in addrs {
        let mut one = cfg.clone();
        one.hostaddr(addr.ip());
        if let Err(e) = connect_client(&one, ssl_required).await {
            if !is_unreachable(&e) {
                return e;
            }
        }
    }
    err
}

/// The socket never reached a Postgres server (refused, unreachable, timed out)
fn is_unreachable(e: &tokio_postgres::Error) -> bool {
    e.as_db_error().is_none() && e.to_string().starts_with("error connecting to server")
}

fn pg_message(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        let mut msg = db.message().to_string();
        if let Some(d) = db.detail() {
            msg.push_str(&format!("\n{d}"));
        }
        if let Some(h) = db.hint() {
            msg.push_str(&format!("\nHint: {h}"));
        }
        return msg;
    }
    // IO and protocol errors also hide their cause behind a short label
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        msg.push_str(&format!(": {s}"));
        src = s.source();
    }
    msg
}

fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[async_trait]
impl DatabaseSession for PostgresSession {
    async fn ping(&self) -> Result<Duration, DbError> {
        let start = Instant::now();
        self.client
            .execute("SELECT 1", &[])
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))?;
        Ok(start.elapsed())
    }

    async fn introspect(&self) -> Result<SchemaCatalog, DbError> {
        self.catalog_where(None).await
    }

    /// Many schemas: only the one unqualified names resolve to, the rest when opened
    async fn load_catalog(&self) -> Result<SchemaCatalog, DbError> {
        let c = self.catalog_where(Some("current_schema()")).await?;
        if c.schemas.len() > EAGER_SCHEMAS {
            Ok(c.lazy())
        } else {
            self.introspect().await
        }
    }

    async fn introspect_schema(&self, schema: &str) -> Result<Vec<TableSchema>, DbError> {
        Ok(self
            .catalog_where(Some(&self.dialect().literal(&DbValue::Text(schema.into()))))
            .await?
            .tables)
    }

    async fn execute(&self, sql: &str) -> Result<QueryResult, DbError> {
        if self.read_only && is_mutation(sql) {
            return Err(DbError::ReadOnlyViolation);
        }
        // Manual-commit mode: the first statement opens a transaction the user commits explicitly (E9)
        let verb = tx_verb(sql);
        if self.tx.manual() && !self.tx.open() && verb.is_none() && !is_read(sql) {
            self.client
                .batch_execute("BEGIN")
                .await
                .map_err(|e| DbError::SqlError(e.to_string()))?;
            self.tx.set_open(true);
        }
        let result = self.run_statement(sql).await;
        match verb {
            Some(TxVerb::Begin) if result.is_ok() => self.tx.set_open(true),
            // COMMIT/ROLLBACK end the transaction even when they report an error
            Some(TxVerb::End) => self.tx.set_open(false),
            _ => {}
        }
        result
    }

    async fn execute_stream(
        &self,
        sql: &str,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<Result<QueryChunk, DbError>>,
    ) -> Result<(), DbError> {
        if self.read_only && is_mutation(sql) {
            return Err(DbError::ReadOnlyViolation);
        }
        let verb = tx_verb(sql);
        if self.tx.manual() && !self.tx.open() && verb.is_none() && !is_read(sql) {
            self.client
                .batch_execute("BEGIN")
                .await
                .map_err(|e| DbError::SqlError(e.to_string()))?;
            self.tx.set_open(true);
        }
        let result = self.run_statement_stream(sql, chunk_size, tx).await;
        match verb {
            Some(TxVerb::Begin) if result.is_ok() => self.tx.set_open(true),
            Some(TxVerb::End) => self.tx.set_open(false),
            _ => {}
        }
        result
    }

    async fn apply_edits(
        &self,
        table_name: &str,
        changes: &PendingChanges,
    ) -> Result<usize, DbError> {
        if self.read_only {
            return Err(DbError::ReadOnlyViolation);
        }
        let statements = changes.generate_sql(table_name, self.dialect());
        if statements.is_empty() {
            return Ok(0);
        }

        // Inside a transaction (open, or about to be in manual mode) a savepoint keeps a failed
        // submit from undoing the user's other work; otherwise the batch is its own transaction.
        let keep_open = self.tx.open() || self.tx.manual();
        if !self.tx.open() {
            self.batch("BEGIN").await?;
            self.tx.set_open(keep_open);
        }
        if keep_open {
            self.batch("SAVEPOINT quarry_edits").await?;
        }
        for sql in &statements {
            let failure = match self.client.execute(sql.as_str(), &[]).await {
                Ok(1) => continue,
                Ok(_) => DbError::ConcurrentModification,
                Err(e) => DbError::SqlError(e.to_string()),
            };
            let _ = self
                .batch(if keep_open {
                    "ROLLBACK TO SAVEPOINT quarry_edits"
                } else {
                    "ROLLBACK"
                })
                .await;
            return Err(failure);
        }
        self.batch(if keep_open {
            "RELEASE SAVEPOINT quarry_edits"
        } else {
            "COMMIT"
        })
        .await?;
        Ok(statements.len())
    }

    fn monitor(&self) -> Option<&dyn crate::monitor::Monitor> {
        Some(self)
    }

    fn dumper(&self) -> Option<&dyn crate::dump::Dumper> {
        Some(self)
    }

    async fn objects(&self, schema: &str) -> Result<Vec<crate::schema::SchemaObject>, DbError> {
        self.list_objects(schema).await
    }

    async fn object_ddl(
        &self,
        _schema: &str,
        obj: &crate::schema::SchemaObject,
    ) -> Result<String, DbError> {
        self.definition(obj).await
    }

    /// Postgres doesn't keep DDL: CREATE TABLE comes from the catalog, the rest from pg_catalog
    async fn table_info(&self, table: &TableSchema) -> Result<TableInfo, DbError> {
        let rel = format!(
            "{}::regclass",
            sql_string(
                &self
                    .dialect()
                    .qualified(&table.schema_name, &table.table_name)
            )
        );
        let extra = self.run_statement(&format!(
            "SELECT format('ALTER TABLE %s ADD CONSTRAINT %I %s', conrelid::regclass, conname, pg_get_constraintdef(oid)) \
             FROM pg_constraint WHERE conrelid = {rel} AND contype IN ('c', 'u', 'x') \
             UNION ALL SELECT pg_get_indexdef(indexrelid) FROM pg_index \
             WHERE indrelid = {rel} AND indexrelid NOT IN (SELECT conindid FROM pg_constraint WHERE conrelid = {rel}) \
             UNION ALL SELECT format('COMMENT ON TABLE %s IS %L', {rel}, obj_description({rel}, 'pg_class')) \
             WHERE obj_description({rel}, 'pg_class') IS NOT NULL \
             UNION ALL SELECT format('COMMENT ON COLUMN %s.%I IS %L', {rel}, attname, col_description(attrelid, attnum)) \
             FROM pg_attribute WHERE attrelid = {rel} AND attnum > 0 AND NOT attisdropped AND col_description(attrelid, attnum) IS NOT NULL"
        )).await?;
        let indexes = self.run_statement(&format!(
            "SELECT i.relname, ix.indisunique, array_to_string(ARRAY(SELECT pg_get_indexdef(ix.indexrelid, k + 1, true) \
             FROM generate_subscripts(ix.indkey, 1) AS k ORDER BY k), ', ') \
             FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid WHERE ix.indrelid = {rel} ORDER BY i.relname"
        )).await?;
        let mut parts = vec![format!(
            "-- Rebuilt from the catalog\n{}",
            table.create_sql(self.dialect())
        )];
        parts.extend(
            extra
                .rows
                .iter()
                .map(|r| format!("{};", r[0].to_display_string().trim_end_matches(';'))),
        );
        // Extras are best-effort: a missing privilege shouldn't hide the DDL
        let comments = self.run_statement(&format!(
            "SELECT attname, col_description(attrelid, attnum) FROM pg_attribute \
             WHERE attrelid = {rel} AND attnum > 0 AND NOT attisdropped AND col_description(attrelid, attnum) IS NOT NULL \
             UNION ALL SELECT '', obj_description({rel}, 'pg_class') WHERE obj_description({rel}, 'pg_class') IS NOT NULL"
        )).await;
        let triggers = self.run_statement(&format!(
            "SELECT tgname, pg_get_triggerdef(oid) FROM pg_trigger WHERE tgrelid = {rel} AND NOT tgisinternal ORDER BY 1"
        )).await;
        let stats = self.run_statement(&format!(
            "SELECT CASE WHEN c.reltuples < 0 THEN 'not analyzed' ELSE c.reltuples::bigint::text END AS \"Rows (estimate)\", \
             pg_size_pretty(pg_total_relation_size(c.oid)) AS \"Total size\", \
             pg_size_pretty(pg_relation_size(c.oid)) AS \"Table size\", \
             pg_size_pretty(pg_indexes_size(c.oid)) AS \"Index size\", \
             coalesce(greatest(s.last_vacuum, s.last_autovacuum)::text, 'never') AS \"Last vacuum\", \
             coalesce(greatest(s.last_analyze, s.last_autoanalyze)::text, 'never') AS \"Last analyze\" \
             FROM pg_class c LEFT JOIN pg_stat_all_tables s ON s.relid = c.oid WHERE c.oid = {rel}"
        )).await;
        Ok(TableInfo {
            ddl: parts.join("\n\n"),
            indexes: crate::schema::index_rows(&indexes),
            comments: comments
                .map(|r| crate::schema::pair_rows(&r))
                .unwrap_or_default(),
            triggers: triggers
                .map(|r| crate::schema::pair_rows(&r))
                .unwrap_or_default(),
            stats: stats
                .map(|r| crate::schema::labelled_row(&r))
                .unwrap_or_default(),
        })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn tx(&self) -> &TxState {
        &self.tx
    }

    fn dialect(&self) -> &'static dyn crate::Dialect {
        &crate::dialect::Postgres
    }
}

impl PostgresSession {
    async fn batch(&self, sql: &str) -> Result<(), DbError> {
        self.client
            .batch_execute(sql)
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))
    }

    async fn get_types(&self, sql: &str) -> Option<Vec<Type>> {
        let is_mutation_stmt = is_mutation(sql);
        let might_return_rows = !is_mutation_stmt || has_returning(sql);
        if might_return_rows {
            let cached = self
                .type_cache
                .lock()
                .ok()
                .and_then(|c| c.get(sql).cloned());
            if cached.is_some() {
                cached
            } else {
                let fetched: Option<Vec<Type>> = self
                    .client
                    .prepare(sql)
                    .await
                    .ok()
                    .map(|stmt| stmt.columns().iter().map(|c| c.type_().clone()).collect());
                if let Some(ref t) = fetched {
                    if let Ok(mut cache) = self.type_cache.lock() {
                        if cache.len() >= 256 {
                            cache.clear();
                        }
                        cache.insert(sql.to_string(), t.clone());
                    }
                }
                fetched
            }
        } else {
            None
        }
    }

    async fn run_statement(&self, sql: &str) -> Result<QueryResult, DbError> {
        let start = Instant::now();
        let types = self.get_types(sql).await;

        // Streamed so rows past MAX_ROWS are counted, not kept. The stream is read to the end
        // either way, so the connection stays in step for the next statement.
        let messages = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(statement_err)?;
        futures_util::pin_mut!(messages);

        let mut columns = Vec::new();
        let mut row_buffer = RowBuffer::default();
        let mut affected = 0;
        while let Some(msg) = futures_util::TryStreamExt::try_next(&mut messages)
            .await
            .map_err(statement_err)?
        {
            match msg {
                SimpleQueryMessage::RowDescription(cols) => {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                    row_buffer = RowBuffer::new(columns.len());
                }
                SimpleQueryMessage::Row(_) if row_buffer.len() >= crate::session::MAX_ROWS => {}
                SimpleQueryMessage::Row(row) => {
                    for i in 0..row.len() {
                        let val = decode_text(row.get(i), types.as_ref().and_then(|t| t.get(i)));
                        row_buffer.column_mut(i).push(val);
                    }
                    row_buffer.increment_row_count();
                }
                SimpleQueryMessage::CommandComplete(n) => affected = n,
                _ => {}
            }
        }

        Ok(QueryResult {
            columns,
            rows: row_buffer,
            rows_affected: affected,
            execution_time: start.elapsed(),
            statement: sql.to_string(),
        })
    }

    async fn run_statement_stream(
        &self,
        sql: &str,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<Result<QueryChunk, DbError>>,
    ) -> Result<(), DbError> {
        let sql = sql.trim().trim_end_matches(';');
        if self.read_only && is_mutation(sql) && !has_returning(sql) {
            return Err(DbError::ReadOnlyViolation);
        }

        let start = Instant::now();
        let types = self.get_types(sql).await;

        let messages = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(statement_err)?;
        futures_util::pin_mut!(messages);

        let mut columns = Vec::new();
        let mut row_buffer = RowBuffer::default();
        let mut affected = 0;
        let mut total_seen = 0u64;

        while let Some(msg) = futures_util::TryStreamExt::try_next(&mut messages)
            .await
            .map_err(statement_err)?
        {
            match msg {
                SimpleQueryMessage::RowDescription(cols) => {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                    row_buffer = RowBuffer::new(columns.len());
                }
                SimpleQueryMessage::Row(row) => {
                    total_seen += 1;
                    if total_seen <= crate::session::MAX_ROWS as u64 {
                        for i in 0..row.len() {
                            let val =
                                decode_text(row.get(i), types.as_ref().and_then(|t| t.get(i)));
                            row_buffer.column_mut(i).push(val);
                        }
                        row_buffer.increment_row_count();
                    }
                    if row_buffer.len() >= chunk_size {
                        let chunk = QueryChunk {
                            statement_index: 0,
                            columns: columns.clone(),
                            rows: std::mem::replace(&mut row_buffer, RowBuffer::new(columns.len())),
                            rows_affected: total_seen,
                            is_last: false,
                            execution_time: start.elapsed(),
                            statement: sql.to_string(),
                        };
                        if tx.send(Ok(chunk)).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                SimpleQueryMessage::CommandComplete(n) => affected = n,
                _ => {}
            }
        }

        let chunk = QueryChunk {
            statement_index: 0,
            columns,
            rows: row_buffer,
            rows_affected: if total_seen > 0 { total_seen } else { affected },
            is_last: true,
            execution_time: start.elapsed(),
            statement: sql.to_string(),
        };
        let _ = tx.send(Ok(chunk)).await;
        Ok(())
    }
}

/// Checks whether a mutation statement contains a RETURNING clause
fn has_returning(sql: &str) -> bool {
    crate::lexer::SqlLexer::new(sql).any(|tok| tok.is_keyword("RETURNING"))
}

/// Converts a text-protocol value into a typed DbValue. Unknown types stay as their exact text.
fn decode_text(text: Option<&str>, ty: Option<&Type>) -> DbValue {
    let Some(t) = text else { return DbValue::Null };
    let text = || DbValue::Text(t.to_string());
    let Some(ty) = ty else {
        // Fallback heuristic if type information is unavailable (e.g. non-preparable statements)
        let looks_json =
            (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'));
        if looks_json {
            if let Ok(j) = serde_json::from_str(t) {
                return DbValue::Json(j);
            }
        }
        return text();
    };
    match *ty {
        Type::BOOL => DbValue::Boolean(t == "t"),
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => {
            t.parse().map(DbValue::Int).unwrap_or_else(|_| text())
        }
        Type::FLOAT4 | Type::FLOAT8 => t.parse().map(DbValue::Float).unwrap_or_else(|_| text()),
        Type::NUMERIC => DbValue::Decimal(t.to_string()),
        Type::JSON | Type::JSONB => serde_json::from_str(t)
            .map(DbValue::Json)
            .unwrap_or_else(|_| text()),
        Type::BYTEA => t
            .strip_prefix("\\x")
            .and_then(|hex| {
                (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                    .collect()
            })
            .map(DbValue::Blob)
            .unwrap_or_else(text),
        _ => text(),
    }
}

impl PostgresSession {
    /// Everything (`only` = None) or one schema: `only` is a SQL expression for its name
    async fn catalog_where(&self, only: Option<&str>) -> Result<SchemaCatalog, DbError> {
        let f = |col: &str| {
            only.map(|e| format!(" AND {col} = {e}"))
                .unwrap_or_default()
        };
        let schemas_rows = self.client.query(
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY schema_name",
            &[],
        ).await.map_err(|e| DbError::SqlError(e.to_string()))?;

        let schemas: Vec<String> = schemas_rows.iter().map(|r| r.get(0)).collect();

        let tables_query = format!(
            r#"
            SELECT 
                table_schema, 
                table_name, 
                table_type = 'VIEW' as is_view
            FROM information_schema.tables 
            WHERE table_schema NOT IN ('pg_catalog', 'information_schema'){}
            ORDER BY table_schema, table_name;
        "#,
            f("table_schema")
        );

        let table_rows = self
            .client
            .query(&tables_query, &[])
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))?;

        let columns_query = format!(
            r#"
            SELECT 
                table_schema,
                table_name,
                column_name,
                data_type,
                is_nullable = 'YES' as nullable,
                column_default,
                ordinal_position
            FROM information_schema.columns
            WHERE table_schema NOT IN ('pg_catalog', 'information_schema'){}
            ORDER BY table_schema, table_name, ordinal_position;
        "#,
            f("table_schema")
        );

        let col_rows = self
            .client
            .query(&columns_query, &[])
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))?;

        // Primary keys query
        let pks_query = format!(
            r#"
            SELECT 
                kcu.table_schema,
                kcu.table_name,
                kcu.column_name
            FROM information_schema.table_constraints tc
            JOIN information_schema.key_column_usage kcu 
              ON tc.constraint_name = kcu.constraint_name 
             AND tc.table_schema = kcu.table_schema
            WHERE tc.constraint_type = 'PRIMARY KEY'{};
        "#,
            f("kcu.table_schema")
        );

        let pk_rows = self
            .client
            .query(&pks_query, &[])
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))?;

        // Foreign keys, one row per referencing column (G5)
        let fks_query = format!(
            r#"
            SELECT kcu.table_schema, kcu.table_name, kcu.column_name,
                   ccu.table_schema, ccu.table_name, ccu.column_name
            FROM information_schema.table_constraints tc
            JOIN information_schema.key_column_usage kcu
              ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema
            JOIN information_schema.constraint_column_usage ccu
              ON ccu.constraint_name = tc.constraint_name AND ccu.constraint_schema = tc.table_schema
            WHERE tc.constraint_type = 'FOREIGN KEY'{};
        "#,
            f("kcu.table_schema")
        );
        let fk_rows = self
            .client
            .query(&fks_query, &[])
            .await
            .map_err(|e| DbError::SqlError(e.to_string()))?;

        let mut tables = Vec::new();

        for trow in table_rows {
            let schema_name: String = trow.get(0);
            let table_name: String = trow.get(1);
            let is_view: bool = trow.get(2);

            let table_pks: Vec<String> = pk_rows
                .iter()
                .filter(|r| {
                    r.get::<_, String>(0) == schema_name && r.get::<_, String>(1) == table_name
                })
                .map(|r| r.get::<_, String>(2))
                .collect();

            let columns: Vec<ColumnSchema> = col_rows
                .iter()
                .filter(|r| {
                    r.get::<_, String>(0) == schema_name && r.get::<_, String>(1) == table_name
                })
                .map(|r| {
                    let col_name: String = r.get(2);
                    let raw_type: String = r.get(3);
                    let is_nullable: bool = r.get(4);
                    let default_val: Option<String> = r.get(5);
                    let ord: i32 = r.get(6);
                    let is_pk = table_pks.contains(&col_name);

                    ColumnSchema {
                        name: col_name,
                        data_type: ColumnType::from_sql_str(&raw_type),
                        raw_type_name: raw_type,
                        is_nullable,
                        is_primary_key: is_pk,
                        default_value: default_val,
                        ordinal_position: ord as usize,
                    }
                })
                .collect();

            let foreign_keys = fk_rows
                .iter()
                .filter(|r| {
                    r.get::<_, String>(0) == schema_name && r.get::<_, String>(1) == table_name
                })
                .map(|r| ForeignKeyRef {
                    from_column: r.get(2),
                    to_schema: r.get(3),
                    to_table: r.get(4),
                    to_column: r.get(5),
                })
                .collect();
            tables.push(TableSchema {
                schema_name,
                table_name,
                is_view,
                columns,
                primary_keys: table_pks,
                foreign_keys,
            });
        }

        let default_schema = self
            .client
            .query_one("SELECT current_schema()", &[])
            .await
            .ok()
            .and_then(|r| r.get(0));
        Ok(SchemaCatalog {
            schemas,
            tables,
            default_schema,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_text_protocol_values() {
        assert_eq!(decode_text(None, Some(&Type::INT4)), DbValue::Null);
        assert_eq!(
            decode_text(Some("t"), Some(&Type::BOOL)),
            DbValue::Boolean(true)
        );
        assert_eq!(
            decode_text(Some("9223372036854775807"), Some(&Type::INT8)),
            DbValue::Int(i64::MAX)
        );
        assert_eq!(
            decode_text(Some("12345678901234567890.123456789"), Some(&Type::NUMERIC)),
            DbValue::Decimal("12345678901234567890.123456789".into())
        );
        assert_eq!(
            decode_text(Some("\\x00ff"), Some(&Type::BYTEA)),
            DbValue::Blob(vec![0, 255])
        );
        assert_eq!(
            decode_text(Some("{1,2}"), Some(&Type::INT4_ARRAY)),
            DbValue::Text("{1,2}".into())
        );
        assert_eq!(
            decode_text(Some(""), Some(&Type::TEXT)),
            DbValue::Text(String::new())
        );
    }

    #[test]
    fn reads_back_error_position() {
        use crate::session::error_position;
        assert_eq!(
            error_position("db error: ERROR: syntax error at or near \"form\" (at character 10)"),
            Some(10)
        );
        assert_eq!(
            error_position("db error: ERROR: relation \"x\" does not exist"),
            None
        );
    }

    #[test]
    fn detects_has_returning_safely() {
        assert!(has_returning(
            "INSERT INTO users (name) VALUES ('a') RETURNING id"
        ));
        assert!(has_returning("UPDATE users SET name = 'b' returning *;"));
        assert!(has_returning(
            "DELETE FROM users WHERE id = 1 RETURNING id, name"
        ));
        // Does not trigger for strings or comments
        assert!(!has_returning(
            "INSERT INTO users (name) VALUES ('RETURNING')"
        ));
        assert!(!has_returning(
            "/* RETURNING */ INSERT INTO users (name) VALUES ('a')"
        ));
        assert!(!has_returning(
            "-- RETURNING\nINSERT INTO users (name) VALUES ('a')"
        ));
        assert!(!has_returning("INSERT INTO users (name) VALUES ('a')"));
    }

    #[test]
    fn decodes_without_type_info_with_fallback() {
        assert_eq!(decode_text(None, None), DbValue::Null);
        assert_eq!(
            decode_text(Some("hello"), None),
            DbValue::Text("hello".into())
        );
        assert_eq!(
            decode_text(Some("{\"a\": 1}"), None),
            DbValue::Json(serde_json::json!({"a": 1}))
        );
        assert_eq!(
            decode_text(Some("[1, 2]"), None),
            DbValue::Json(serde_json::json!([1, 2]))
        );
        assert_eq!(
            decode_text(Some("{not valid json}"), None),
            DbValue::Text("{not valid json}".into())
        );
    }
}
