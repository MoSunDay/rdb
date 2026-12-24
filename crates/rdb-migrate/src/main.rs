//! `rdb-migrate-sqlite`: offline streaming SQLite/Turso snapshot migration and
//! SHA-256 reconciliation CLI. Exits `0` iff all tables match with 0 FK errors.

use std::path::PathBuf;

use rdb_migrate::{render_markdown, run_migration, MigrateOpts, DEFAULT_BATCH_SIZE};
use rdb_sql_client::{parse_database_url, RdbDatabase, ReadPreference};

const USAGE: &str = "usage: rdb-migrate-sqlite --source <sqlite_snapshot> --target <rdb_dir_or_url> \
                     [--token <tok>] [--batch-size <N>] [--report-json <path>] [--report-md <path>] \
                     [--verify-only]";

struct CliArgs {
    source: PathBuf,
    target: String,
    token: String,
    batch_size: usize,
    report_json: Option<PathBuf>,
    report_md: Option<PathBuf>,
    verify_only: bool,
}

fn parse_cli(args: &[String]) -> Result<CliArgs, String> {
    let mut source: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut token = std::env::var("RDB_AUTH_TOKEN").unwrap_or_default();
    let mut batch_size = DEFAULT_BATCH_SIZE;
    let mut report_json: Option<PathBuf> = None;
    let mut report_md: Option<PathBuf> = None;
    let mut verify_only = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--verify-only" => verify_only = true,
            "--source" => {
                i += 1;
                source = Some(PathBuf::from(args.get(i).ok_or("--source needs a path")?));
            }
            "--target" => {
                i += 1;
                target = Some(args.get(i).ok_or("--target needs a path or URL")?.clone());
            }
            "--token" => {
                i += 1;
                token = args.get(i).ok_or("--token needs a value")?.clone();
            }
            "--batch-size" => {
                i += 1;
                batch_size = args
                    .get(i)
                    .ok_or("--batch-size needs a value")?
                    .parse::<usize>()
                    .map_err(|_| "invalid --batch-size")?;
            }
            "--report-json" => {
                i += 1;
                report_json = Some(PathBuf::from(
                    args.get(i).ok_or("--report-json needs a path")?,
                ));
            }
            "--report-md" => {
                i += 1;
                report_md = Some(PathBuf::from(
                    args.get(i).ok_or("--report-md needs a path")?,
                ));
            }
            other => return Err(format!("unknown flag '{other}'\n{USAGE}")),
        }
        i += 1;
    }

    Ok(CliArgs {
        source: source.ok_or_else(|| format!("--source is required\n{USAGE}"))?,
        target: target.ok_or_else(|| format!("--target is required\n{USAGE}"))?,
        token,
        batch_size,
        report_json,
        report_md,
        verify_only,
    })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let endpoint = match parse_database_url(&cli.target, &cli.token, ReadPreference::Primary) {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("invalid --target: {e}");
            std::process::exit(2);
        }
    };
    let db = match endpoint {
        rdb_sql_client::RdbEndpoint::Embedded {
            path,
            read_only: false,
        } if !cli.verify_only => {
            RdbDatabase::open_local_with_sync(path, rdb_sql_client::SyncMode::Normal)
        }
        other => RdbDatabase::open(other),
    };
    let db = match db {
        Ok(d) => d,
        Err(e) => {
            eprintln!("open target failed: {e}");
            std::process::exit(1);
        }
    };
    let opts = MigrateOpts {
        source: cli.source,
        target_label: cli.target,
        batch_size: cli.batch_size,
        verify_only: cli.verify_only,
    };
    match run_migration(&opts, &db).await {
        Ok(report) => {
            let json = serde_json::to_string_pretty(&report).unwrap_or_default();
            let md = render_markdown(&report);
            if let Some(p) = &cli.report_json {
                let _ = std::fs::write(p, &json);
            }
            if let Some(p) = &cli.report_md {
                let _ = std::fs::write(p, &md);
            }
            println!("{json}");
            if !report.passed {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("migration failed: {e}");
            std::process::exit(1);
        }
    }
}
