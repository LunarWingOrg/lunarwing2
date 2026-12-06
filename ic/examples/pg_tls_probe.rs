//! Manual probe: connect to a PostgreSQL URL with a chosen KEX policy and
//! print the negotiated group. Used while developing `db::tls` (WI#1053).
//!
//! ```text
//! cargo run --example pg_tls_probe -- "host=localhost port=5432 user=postgres dbname=postgres sslmode=require" hybrid-first
//! ```

use lunarwing::config::SslMode;
use lunarwing::db::tls::create_pool_with_policy_and_roots;
use lunarwing::db::tls_kex::{DbTlsKexPolicy, observations};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .expect("usage: pg_tls_probe <conninfo> <policy>");
    let policy: DbTlsKexPolicy = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "hybrid-first".to_string())
        .parse()
        .expect("policy: hybrid-first|hybrid-required|classical-only");

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "lunarwing=debug".into()),
        )
        .try_init();

    let mut config = deadpool_postgres::Config::new();
    config.url = Some(url);
    config.pool = Some(deadpool_postgres::PoolConfig {
        max_size: 1,
        ..Default::default()
    });

    let roots = std::env::args().nth(3).map(|path| {
        let pem = std::fs::read(path).expect("read CA file");
        rustls_pemfile::certs(&mut std::io::BufReader::new(pem.as_slice()))
            .collect::<Result<Vec<_>, _>>()
            .expect("parse CA file")
    });
    let pool = create_pool_with_policy_and_roots(
        &config,
        SslMode::Require,
        policy,
        roots.as_deref().unwrap_or(&[]),
    )?;
    match pool.get().await {
        Ok(client) => {
            client.simple_query("SELECT 1").await?;
            println!("policy={policy} observations={:?}", observations());
        }
        Err(error) => {
            println!("policy={policy} FAILED: {error}");
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                println!("  caused by: {cause}");
                source = cause.source();
            }
        }
    }
    Ok(())
}
