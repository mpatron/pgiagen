use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufWriter, Write},
    net::{IpAddr, ToSocketAddrs},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use postgres::{Client, Config};

const INSERT_BATCH_SIZE: usize = 100;
const BEGIN: &str = "BEGIN;\n";
const COMMIT: &str = "COMMIT;\n";

#[derive(Debug, Parser)]
#[command(version, about = "Generate a data-only SQL file of a requested size")]
struct Args {
    /// Desired SQL file size (for example: 200Mo, 1GiB, 5000000B)
    #[arg(long, value_parser = parse_size)]
    size: u64,

    /// PostgreSQL server host
    #[arg(long, env = "PGHOST", default_value = "localhost")]
    host: String,

    /// PostgreSQL server port
    #[arg(long, env = "PGPORT", default_value_t = 5432)]
    port: u16,

    /// PostgreSQL username
    #[arg(long, env = "PGUSER")]
    username: String,

    /// PostgreSQL password; prefer the PGPASSWORD environment variable
    #[arg(long, env = "PGPASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// Trusted PEM CA certificate for servers using a private or self-signed CA
    #[arg(long, env = "PGSSLROOTCERT")]
    ssl_root_cert: Option<PathBuf>,

    /// Expected DNS name in the TLS certificate when it differs from --host
    #[arg(long)]
    ssl_hostname: Option<String>,

    /// Source database to read
    #[arg(long, env = "PGDATABASE")]
    database: String,

    /// Schema to inspect
    #[arg(long, default_value = "public")]
    schema: String,

    /// Write to a file instead of standard output
    #[arg(short, long)]
    output: Option<PathBuf>,
}

#[derive(Debug)]
struct Column {
    name: String,
    insertable: bool,
    auto_increment: bool,
}

struct TablePlan {
    insert_prefix: String,
    tuples: Vec<String>,
}

struct LoadedTables {
    plans: Vec<TablePlan>,
    skipped: Vec<(String, String)>,
}

struct GenerationStats {
    bytes_written: u64,
    rows_written: u64,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut config = Config::new();
    config
        .port(args.port)
        .user(&args.username)
        .dbname(&args.database);
    configure_hosts(
        &mut config,
        &args.host,
        args.port,
        args.ssl_hostname.as_deref(),
    )?;
    if let Some(password) = &args.password {
        config.password(password);
    }

    let mut tls_builder = native_tls::TlsConnector::builder();
    if let Some(path) = &args.ssl_root_cert {
        let pem = fs::read(path)
            .with_context(|| format!("could not read CA certificate {}", path.display()))?;
        let certificate = native_tls::Certificate::from_pem(&pem)
            .with_context(|| format!("invalid PEM CA certificate {}", path.display()))?;
        tls_builder.add_root_certificate(certificate);
    }
    let tls_connector = tls_builder.build().context("could not initialize TLS")?;
    let tls = postgres_native_tls::MakeTlsConnector::new(tls_connector);
    let mut client = config.connect(tls).context(
        "could not connect to the source PostgreSQL database using TLS; \
             for a private CA, provide its trusted PEM certificate with --ssl-root-cert; \
             if the certificate DNS name differs from --host, set --ssl-hostname",
    )?;

    let loaded_tables = load_table_plans(&mut client, &args.schema)?;
    for (table, reason) in &loaded_tables.skipped {
        eprintln!("Skipping {table}: {reason}");
    }

    let stats = if let Some(path) = args.output {
        let file = File::create(&path)
            .with_context(|| format!("could not create output file {}", path.display()))?;
        let mut writer = BufWriter::new(file);
        let stats = generate_sql(&loaded_tables.plans, args.size, &mut writer)?;
        writer.flush().context("could not flush output file")?;
        stats
    } else {
        let stdout = io::stdout();
        let mut writer = BufWriter::new(stdout.lock());
        let stats = generate_sql(&loaded_tables.plans, args.size, &mut writer)?;
        writer.flush().context("could not flush standard output")?;
        stats
    };

    eprintln!(
        "Generated {} bytes of SQL with {} INSERT rows.",
        stats.bytes_written, stats.rows_written
    );
    Ok(())
}

fn configure_hosts(
    config: &mut Config,
    host: &str,
    port: u16,
    ssl_hostname: Option<&str>,
) -> Result<()> {
    let Some(ssl_hostname) = ssl_hostname else {
        config.host(host);
        return Ok(());
    };

    let resolved_addresses = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("could not resolve PostgreSQL host {host}"))?;
    let mut seen_addresses = HashSet::new();
    let addresses: Vec<IpAddr> = resolved_addresses
        .map(|address| address.ip())
        .filter(|address| seen_addresses.insert(*address))
        .collect();
    if addresses.is_empty() {
        bail!("PostgreSQL host {host} resolved to no IP addresses");
    }

    for address in addresses {
        config.host(ssl_hostname).hostaddr(address);
    }
    Ok(())
}

fn load_table_plans(client: &mut Client, schema: &str) -> Result<LoadedTables> {
    let tables = client.query(
        "SELECT c.oid, n.nspname, c.relname
         FROM pg_catalog.pg_class AS c
         JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = $1
           AND c.relkind IN ('r', 'p')
           AND NOT c.relispartition
         ORDER BY c.relname",
        &[&schema],
    )?;

    let mut plans = Vec::new();
    let mut skipped = Vec::new();

    for table_row in tables {
        let oid: u32 = table_row.get("oid");
        let table_schema: String = table_row.get("nspname");
        let table_name: String = table_row.get("relname");
        let qualified_name = format!(
            "{}.{}",
            quote_identifier(&table_schema),
            quote_identifier(&table_name)
        );

        let column_rows = client.query(
            "SELECT a.attname,
                    a.attidentity::text AS identity_kind,
                    a.attgenerated::text AS generated_kind,
                    COALESCE(pg_catalog.pg_get_expr(d.adbin, d.adrelid), '') AS default_expr
             FROM pg_catalog.pg_attribute AS a
             LEFT JOIN pg_catalog.pg_attrdef AS d
               ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE a.attrelid = $1
               AND a.attnum > 0
               AND NOT a.attisdropped
             ORDER BY a.attnum",
            &[&oid],
        )?;

        let columns: Vec<Column> = column_rows
            .iter()
            .map(|row| {
                let identity_kind: String = row.get("identity_kind");
                let generated_kind: String = row.get("generated_kind");
                let default_expr: String = row.get("default_expr");
                let sequence_default = default_expr.trim_start().starts_with("nextval(");
                let auto_increment = !identity_kind.is_empty() || sequence_default;
                let insertable =
                    identity_kind.is_empty() && generated_kind.is_empty() && !sequence_default;

                Column {
                    name: row.get("attname"),
                    insertable,
                    auto_increment,
                }
            })
            .collect();

        let generated_key_columns: HashSet<&str> = columns
            .iter()
            .filter(|column| column.auto_increment)
            .map(|column| column.name.as_str())
            .collect();

        let indexes = client.query(
            "SELECT i.indpred IS NOT NULL AS is_partial,
                    i.indexprs IS NOT NULL AS has_expressions,
                    ARRAY(
                        SELECT a.attname::text
                        FROM unnest(i.indkey::smallint[]) WITH ORDINALITY AS k(attnum, ordinality)
                        JOIN pg_catalog.pg_attribute AS a
                          ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                        WHERE k.ordinality <= i.indnkeyatts
                        ORDER BY k.ordinality
                    ) AS key_columns
             FROM pg_catalog.pg_index AS i
             WHERE i.indrelid = $1
               AND i.indisunique",
            &[&oid],
        )?;

        let unsafe_unique_index = indexes.iter().any(|index| {
            let is_partial: bool = index.get("is_partial");
            let has_expressions: bool = index.get("has_expressions");
            let key_columns: Vec<String> = index.get("key_columns");
            is_partial
                || has_expressions
                || key_columns.is_empty()
                || !key_columns
                    .iter()
                    .all(|column| generated_key_columns.contains(column.as_str()))
        });

        if unsafe_unique_index {
            skipped.push((
                qualified_name,
                "has a unique index that cannot be safely regenerated".to_owned(),
            ));
            continue;
        }

        let has_exclusion_constraint: bool = client
            .query_one(
                "SELECT EXISTS (
                 SELECT 1
                 FROM pg_catalog.pg_constraint
                 WHERE conrelid = $1 AND contype = 'x'
             )",
                &[&oid],
            )?
            .get(0);
        if has_exclusion_constraint {
            skipped.push((qualified_name, "has an exclusion constraint".to_owned()));
            continue;
        }

        let insertable_columns: Vec<&Column> =
            columns.iter().filter(|column| column.insertable).collect();
        if insertable_columns.is_empty() {
            skipped.push((qualified_name, "has no insertable columns".to_owned()));
            continue;
        }

        let select_list = insertable_columns
            .iter()
            .map(|column| format!("{}::text", quote_identifier(&column.name)))
            .collect::<Vec<_>>()
            .join(", ");
        let select_sql = format!("SELECT {select_list} FROM {qualified_name}");
        let source_rows = client
            .query(&select_sql, &[])
            .with_context(|| format!("could not read rows from {qualified_name}"))?;

        if source_rows.is_empty() {
            skipped.push((qualified_name, "contains no source rows".to_owned()));
            continue;
        }

        let tuples = source_rows
            .iter()
            .map(|row| {
                let values = (0..insertable_columns.len())
                    .map(|index| row.get::<_, Option<String>>(index))
                    .collect::<Vec<_>>();
                render_tuple(&values)
            })
            .collect();

        let insert_columns = insertable_columns
            .iter()
            .map(|column| quote_identifier(&column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let insert_prefix = format!("INSERT INTO {qualified_name} ({insert_columns}) VALUES\n  ");
        plans.push(TablePlan {
            insert_prefix,
            tuples,
        });
    }

    Ok(LoadedTables { plans, skipped })
}

fn generate_sql<W: Write>(
    plans: &[TablePlan],
    target_size: u64,
    writer: &mut W,
) -> Result<GenerationStats> {
    if plans.is_empty() {
        bail!("no tables can be safely expanded in the selected schema");
    }

    let smallest_insert = plans
        .iter()
        .map(|plan| render_statement(plan, 0, 1))
        .min_by_key(String::len)
        .expect("plans is not empty");
    let minimum_size = BEGIN.len() as u64 + smallest_insert.len() as u64 + COMMIT.len() as u64;
    if target_size < minimum_size {
        bail!(
            "requested size is too small: at least {minimum_size} bytes are needed for one INSERT"
        );
    }

    writer.write_all(BEGIN.as_bytes())?;
    let mut bytes_written = BEGIN.len() as u64;
    let mut rows_written = 0_u64;
    let mut offsets = vec![0_usize; plans.len()];
    let mut cursor = 0_usize;
    let mut tables_without_progress = 0_usize;

    while tables_without_progress < plans.len() {
        let table_index = cursor % plans.len();
        cursor += 1;
        let plan = &plans[table_index];
        let available = target_size - bytes_written - COMMIT.len() as u64;
        let max_count = INSERT_BATCH_SIZE;
        let mut statement = None;
        let mut selected_count = 0;

        for count in (1..=max_count).rev() {
            let candidate = render_statement(plan, offsets[table_index], count);
            if candidate.len() as u64 <= available {
                selected_count = count;
                statement = Some(candidate);
                break;
            }
        }

        if let Some(statement) = statement {
            writer.write_all(statement.as_bytes())?;
            bytes_written += statement.len() as u64;
            rows_written += selected_count as u64;
            offsets[table_index] = (offsets[table_index] + selected_count) % plan.tuples.len();
            tables_without_progress = 0;
        } else {
            tables_without_progress += 1;
        }
    }

    if rows_written == 0 {
        bail!("requested size is too small for an INSERT statement");
    }

    writer.write_all(COMMIT.as_bytes())?;
    bytes_written += COMMIT.len() as u64;
    write_sql_padding(writer, target_size - bytes_written)?;

    Ok(GenerationStats {
        bytes_written: target_size,
        rows_written,
    })
}

fn render_statement(plan: &TablePlan, offset: usize, count: usize) -> String {
    let mut statement = plan.insert_prefix.clone();
    for row_index in 0..count {
        if row_index > 0 {
            statement.push_str(",\n  ");
        }
        statement.push_str(&plan.tuples[(offset + row_index) % plan.tuples.len()]);
    }
    statement.push_str(";\n");
    statement
}

fn render_tuple(values: &[Option<String>]) -> String {
    let literals = values
        .iter()
        .map(|value| match value {
            Some(value) => quote_literal(value),
            None => "NULL".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("({literals})")
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn quote_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("''"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{0008}' => escaped.push_str("\\b"),
            '\u{000c}' => escaped.push_str("\\f"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04X}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    format!("E'{escaped}'")
}

fn write_sql_padding<W: Write>(writer: &mut W, padding: u64) -> Result<()> {
    if padding >= 2 {
        writer.write_all(b"--")?;
    }
    let mut remaining = padding.saturating_sub(2);
    if padding == 1 {
        writer.write_all(b" ")?;
        return Ok(());
    }

    const SPACES: [u8; 4096] = [b' '; 4096];
    while remaining > 0 {
        let count = remaining.min(SPACES.len() as u64) as usize;
        writer.write_all(&SPACES[..count])?;
        remaining -= count as u64;
    }
    Ok(())
}

fn parse_size(input: &str) -> std::result::Result<u64, String> {
    let input = input.trim();
    let split_at = input
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(input.len());
    let (number, unit) = input.split_at(split_at);
    let number: f64 = number
        .parse()
        .map_err(|_| format!("invalid size value: {input}"))?;
    if !number.is_finite() || number < 0.0 {
        return Err(format!("invalid size value: {input}"));
    }

    let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" | "o" => 1_u64,
        "kb" | "ko" => 1_000,
        "mb" | "mo" => 1_000_000,
        "gb" | "go" => 1_000_000_000,
        "tb" | "to" => 1_000_000_000_000,
        "kib" | "kio" => 1 << 10,
        "mib" | "mio" => 1 << 20,
        "gib" | "gio" => 1 << 30,
        "tib" | "tio" => 1 << 40,
        _ => return Err(format!("unsupported size unit: {unit}")),
    };

    let bytes = number * multiplier as f64;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        return Err(format!("size is too large: {input}"));
    }
    Ok(bytes.ceil() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use postgres::config::Host;
    use std::net::Ipv4Addr;

    #[test]
    fn parses_si_and_iec_sizes() {
        assert_eq!(parse_size("200Mo").unwrap(), 200_000_000);
        assert_eq!(parse_size("1.5MiB").unwrap(), 1_572_864);
        assert_eq!(parse_size("512").unwrap(), 512);
    }

    #[test]
    fn rejects_invalid_size_values() {
        assert!(parse_size("-1Mo").is_err());
        assert!(parse_size("2XB").is_err());
        assert!(parse_size("NaN").is_err());
    }

    #[test]
    fn escapes_sql_literals_and_identifiers() {
        assert_eq!(quote_literal("O'Brien\\path\n"), "E'O''Brien\\\\path\\n'");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn uses_the_public_ip_but_the_certificate_dns_name() {
        let mut config = Config::new();

        configure_hosts(&mut config, "127.0.0.1", 5432, Some("dvdrentaldb-rw")).unwrap();

        assert_eq!(
            config.get_hosts(),
            &[Host::Tcp("dvdrentaldb-rw".to_owned())]
        );
        assert_eq!(config.get_hostaddrs(), &[IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    }

    #[test]
    fn generates_only_data_statements_at_the_requested_size() {
        let plans = [TablePlan {
            insert_prefix: "INSERT INTO \"public\".\"actor\" (\"name\") VALUES\n  ".to_owned(),
            tuples: vec!["(E'Jane')".to_owned()],
        }];
        let mut output = Vec::new();

        let stats = generate_sql(&plans, 128, &mut output).unwrap();
        let sql = String::from_utf8(output).unwrap();

        assert_eq!(stats.bytes_written, 128);
        assert_eq!(sql.len(), 128);
        assert!(sql.starts_with("BEGIN;\nINSERT INTO"));
        assert!(sql.contains("COMMIT;\n"));
        assert!(!sql.to_ascii_uppercase().contains("CREATE TABLE"));
        assert!(stats.rows_written > 0);
        assert_eq!(sql.matches("E'Jane'").count() as u64, stats.rows_written);
    }

    #[test]
    fn rejects_a_target_too_small_for_one_insert() {
        let plans = [TablePlan {
            insert_prefix: "INSERT INTO t (v) VALUES\n  ".to_owned(),
            tuples: vec!["('x')".to_owned()],
        }];
        assert!(generate_sql(&plans, 5, &mut Vec::new()).is_err());
    }
}
