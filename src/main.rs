//! Génère un script SQL de données à partir d'une base source, sans la modifier.
//! Les lignes existantes servent de modèles; les clés générées sont omises et
//! les tables dont les contraintes uniques ne peuvent être respectées sont ignorées.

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

// Regroupe au plus 100 lignes dans chaque instruction INSERT.
const INSERT_BATCH_SIZE: usize = 100;
// Ces commandes encadrent les INSERT dans une transaction unique.
const BEGIN: &str = "BEGIN;\n";
const COMMIT: &str = "COMMIT;\n";

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Génère un fichier SQL de données d'une taille donnée"
)]
struct Args {
    /// Taille cible du fichier SQL (par exemple : 200Mo, 1GiB, 5000000B)
    #[arg(long, value_parser = parse_size)]
    size: u64,

    /// Hôte PostgreSQL utilisé pour la connexion réseau
    #[arg(long, env = "PGHOST", default_value = "localhost")]
    host: String,

    /// Port du serveur PostgreSQL
    #[arg(long, env = "PGPORT", default_value_t = 5432)]
    port: u16,

    /// Nom de l'utilisateur PostgreSQL
    #[arg(long, env = "PGUSER")]
    username: String,

    /// Mot de passe PostgreSQL; préférer la variable d'environnement PGPASSWORD
    #[arg(long, env = "PGPASSWORD", hide_env_values = true)]
    password: Option<String>,

    /// Certificat CA PEM de confiance si le serveur utilise une CA privée
    #[arg(long, env = "PGSSLROOTCERT")]
    ssl_root_cert: Option<PathBuf>,

    /// Nom DNS attendu dans le certificat TLS s'il diffère de --host
    #[arg(long)]
    ssl_hostname: Option<String>,

    /// Base source à lire
    #[arg(long, env = "PGDATABASE")]
    database: String,

    /// Schéma PostgreSQL à inspecter
    #[arg(long, default_value = "public")]
    schema: String,

    /// Chemin de sortie; par défaut, le SQL est écrit sur stdout
    #[arg(short, long)]
    output: Option<PathBuf>,
}

/// Métadonnées de colonne nécessaires pour décider comment la dupliquer.
#[derive(Debug)]
struct Column {
    /// Nom de la colonne dans la table.
    name: String,
    /// Indique si la colonne peut être fournie dans la liste des INSERT.
    insertable: bool,
    /// Indique si PostgreSQL lui attribue une nouvelle valeur à chaque insertion.
    auto_increment: bool,
}

/// Modèle des INSERT pour une table et les tuples copiés depuis la source.
struct TablePlan {
    /// Début commun aux INSERT, avec les identifiants de table et de colonnes.
    insert_prefix: String,
    /// Valeurs SQL sérialisées des lignes sources, réutilisées en boucle.
    tuples: Vec<String>,
}

/// Plans utilisables et tables ignorées avec leur motif.
struct LoadedTables {
    /// Modèles nécessaires pour construire les INSERT.
    plans: Vec<TablePlan>,
    /// Nom qualifié et explication pour les tables non duplicables.
    skipped: Vec<(String, String)>,
}

/// Mesures utiles pour confirmer la génération sur stderr.
struct GenerationStats {
    /// Nombre total d'octets écrits, padding compris.
    bytes_written: u64,
    /// Nombre de lignes fournies dans les clauses VALUES.
    rows_written: u64,
}

/// Lit les données source, prépare la connexion TLS puis écrit le fichier SQL.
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

    // Le certificat CA fourni s'ajoute aux autorités déjà approuvées par le système.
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

    // Toutes les lectures de la base ont lieu avant de commencer à écrire le SQL.
    let loaded_tables = load_table_plans(&mut client, &args.schema)?;
    for (table, reason) in &loaded_tables.skipped {
        eprintln!("Skipping {table}: {reason}");
    }

    // Le même générateur sert aux deux destinations; BufWriter limite les écritures système.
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

/// Sépare l'adresse utilisée pour TCP du nom DNS à vérifier dans le certificat TLS.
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

    // Le nom TLS peut différer de l'adresse publique : on résout celle-ci pour
    // la connexion TCP, puis on garde le nom interne pour vérifier le certificat.
    // Résoudre explicitement l'hôte est nécessaire uniquement quand le nom TLS
    // demandé est différent : chaque IP est alors associée au nom du certificat.
    let resolved_addresses = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("could not resolve PostgreSQL host {host}"))?;
    // Une même IP peut apparaître plusieurs fois dans les réponses DNS.
    let mut seen_addresses = HashSet::new();
    let addresses: Vec<IpAddr> = resolved_addresses
        .map(|address| address.ip())
        .filter(|address| seen_addresses.insert(*address))
        .collect();
    if addresses.is_empty() {
        bail!("PostgreSQL host {host} resolved to no IP addresses");
    }

    // Chaque IP conserve le même nom attendu dans le certificat.
    for address in addresses {
        config.host(ssl_hostname).hostaddr(address);
    }
    Ok(())
}

/// Inspecte le catalogue PostgreSQL et construit les modèles d'INSERT sûrs.
fn load_table_plans(client: &mut Client, schema: &str) -> Result<LoadedTables> {
    // On visite les tables physiques et les racines partitionnées, pas les vues
    // ni les partitions enfants qui seraient déjà lues via leur table parente.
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

    // Le motif de chaque table ignorée sera remonté à l'utilisateur sur stderr.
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

        // Le catalogue distingue les colonnes identity, calculées et séquencées
        // des colonnes à recopier dans le script.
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
                // Les clés automatiques doivent être omises pour que PostgreSQL
                // en génère de nouvelles; les colonnes calculées le sont aussi.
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

        // Seules les clés automatiques peuvent être omises pour éviter les doublons.
        let generated_key_columns: HashSet<&str> = columns
            .iter()
            .filter(|column| column.auto_increment)
            .map(|column| column.name.as_str())
            .collect();

        // indnkeyatts exclut les colonnes INCLUDE, qui ne participent pas à l'unicité.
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

        // Répéter une valeur sur un index unique non généré ferait échouer
        // l'INSERT; les index complexes sont ignorés par prudence.
        if unsafe_unique_index {
            skipped.push((
                qualified_name,
                "has a unique index that cannot be safely regenerated".to_owned(),
            ));
            continue;
        }

        // Les contraintes EXCLUDE peuvent aussi rejeter une copie identique.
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

        // Sans colonne à fournir, cette version ne tente pas de synthétiser une ligne.
        let insertable_columns: Vec<&Column> =
            columns.iter().filter(|column| column.insertable).collect();
        if insertable_columns.is_empty() {
            skipped.push((qualified_name, "has no insertable columns".to_owned()));
            continue;
        }

        // La conversion en texte permet de sérialiser les types PostgreSQL avec
        // leurs propres formats d'entrée lors de la réexécution des INSERT.
        let select_list = insertable_columns
            .iter()
            .map(|column| format!("{}::text", quote_identifier(&column.name)))
            .collect::<Vec<_>>()
            .join(", ");
        let select_sql = format!("SELECT {select_list} FROM {qualified_name}");
        // Les valeurs non générées, y compris les clés étrangères, restent
        // celles des lignes sources afin que leurs références restent valides.
        let source_rows = client
            .query(&select_sql, &[])
            .with_context(|| format!("could not read rows from {qualified_name}"))?;

        if source_rows.is_empty() {
            skipped.push((qualified_name, "contains no source rows".to_owned()));
            continue;
        }

        // Chaque valeur non NULL sera protégée par quote_literal avant d'être écrite.
        let tuples = source_rows
            .iter()
            .map(|row| {
                let values = (0..insertable_columns.len())
                    .map(|index| row.get::<_, Option<String>>(index))
                    .collect::<Vec<_>>();
                render_tuple(&values)
            })
            .collect();

        // Les colonnes générées sont absentes de cette liste et seront produites
        // par les valeurs par défaut de la base cible.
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

/// Écrit des INSERT jusqu'à atteindre exactement target_size octets.
fn generate_sql<W: Write>(
    plans: &[TablePlan],
    target_size: u64,
    writer: &mut W,
) -> Result<GenerationStats> {
    if plans.is_empty() {
        bail!("no tables can be safely expanded in the selected schema");
    }

    // Vérifier qu'au moins une ligne tient avant d'écrire le début du script.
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
    // offsets mémorise où reprendre les tuples de chaque table; cursor répartit
    // les INSERT entre les tables disponibles.
    let mut bytes_written = BEGIN.len() as u64;
    let mut rows_written = 0_u64;
    let mut offsets = vec![0_usize; plans.len()];
    let mut cursor = 0_usize;
    let mut tables_without_progress = 0_usize;

    // Une ronde complète sans INSERT possible signifie que le reste ne peut
    // accueillir aucun tuple; il sera complété par un commentaire SQL.
    while tables_without_progress < plans.len() {
        let table_index = cursor % plans.len();
        cursor += 1;
        let plan = &plans[table_index];
        // Garder la place pour COMMIT garantit un script transactionnel complet.
        let available = target_size - bytes_written - COMMIT.len() as u64;
        let max_count = INSERT_BATCH_SIZE;
        let mut statement = None;
        let mut selected_count = 0;

        // Tester du plus gros lot au plus petit pour remplir l'espace disponible.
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
            // Le modulo permet de recommencer au début des lignes sources.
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

/// Assemble un INSERT multi-lignes en repartant du tuple indiqué par offset.
fn render_statement(plan: &TablePlan, offset: usize, count: usize) -> String {
    let mut statement = plan.insert_prefix.clone();
    for row_index in 0..count {
        if row_index > 0 {
            statement.push_str(",\n  ");
        }
        // Les tuples sources sont rejoués en boucle pour atteindre le volume cible.
        statement.push_str(&plan.tuples[(offset + row_index) % plan.tuples.len()]);
    }
    statement.push_str(";\n");
    statement
}

/// Transforme une ligne source en liste de valeurs SQL, en gardant NULL distinct.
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

/// Protège un identifiant SQL en doublant les guillemets internes.
fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Protège une valeur textuelle afin qu'elle puisse être relue par PostgreSQL.
fn quote_literal(value: &str) -> String {
    // Les chaînes E'...' permettent d'échapper explicitement les antislashs
    // et les caractères de contrôle issus des valeurs PostgreSQL.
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

/// Complète le fichier avec un commentaire et des espaces sans ajouter de lignes.
fn write_sql_padding<W: Write>(writer: &mut W, padding: u64) -> Result<()> {
    // Un commentaire final complète exactement la taille sans ajouter de données.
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

/// Convertit une taille lisible en nombre entier d'octets.
fn parse_size(input: &str) -> std::result::Result<u64, String> {
    let input = input.trim();
    // Le préfixe numérique peut être fractionnaire; tout le suffixe est l'unité.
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

    // Mo/MB sont décimaux; MiB utilise les puissances de deux.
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
/// Vérifie les conversions, l'échappement SQL et la génération sans serveur PostgreSQL.
mod tests {
    use super::*;
    use postgres::config::Host;
    use std::net::Ipv4Addr;

    /// Les suffixes décimaux et binaires correspondent à des tailles différentes.
    #[test]
    fn parses_si_and_iec_sizes() {
        assert_eq!(parse_size("200Mo").unwrap(), 200_000_000);
        assert_eq!(parse_size("1.5MiB").unwrap(), 1_572_864);
        assert_eq!(parse_size("512").unwrap(), 512);
    }

    /// Les nombres négatifs, unités inconnues et valeurs non numériques sont refusés.
    #[test]
    fn rejects_invalid_size_values() {
        assert!(parse_size("-1Mo").is_err());
        assert!(parse_size("2XB").is_err());
        assert!(parse_size("NaN").is_err());
    }

    /// Les apostrophes, antislashs et guillemets d'identifiants sont échappés.
    #[test]
    fn escapes_sql_literals_and_identifiers() {
        assert_eq!(quote_literal("O'Brien\\path\n"), "E'O''Brien\\\\path\\n'");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
    }

    /// L'IP sert au socket TCP tandis que le nom interne sert à valider TLS.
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

    /// Le fichier atteint la taille exacte et ne contient que des INSERT de données.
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

    /// Un fichier trop petit est refusé avant le début de l'écriture.
    #[test]
    fn rejects_a_target_too_small_for_one_insert() {
        let plans = [TablePlan {
            insert_prefix: "INSERT INTO t (v) VALUES\n  ".to_owned(),
            tuples: vec!["('x')".to_owned()],
        }];
        assert!(generate_sql(&plans, 5, &mut Vec::new()).is_err());
    }
}
