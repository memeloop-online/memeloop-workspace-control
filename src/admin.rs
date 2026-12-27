use std::{
    fs::OpenOptions,
    io::{BufReader, BufWriter},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use clap::{Parser, Subcommand};

use crate::{
    auth::ApiKeyScope,
    config::AppConfig,
    storage::{Database, Principal},
};

const SECONDS_PER_DAY: i64 = 24 * 60 * 60;

#[derive(Debug, Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(flatten)]
    pub config: AppConfig,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the API server and background workers.
    Serve,
    /// Manage users and other control-plane state.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
    /// Run database management operations.
    Database {
        #[command(subcommand)]
        command: DatabaseCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// Create an API user. Pass the high-entropy token through MWC_ADMIN_TOKEN.
    CreateUser {
        #[arg(long)]
        display_name: String,
        #[arg(long, env = "MWC_ADMIN_TOKEN", hide_env_values = true)]
        token: String,
        #[arg(long, default_value_t = false)]
        system_admin: bool,
        /// Lifetime of the initial API key. Rotate it through the settings API before expiry.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=365))]
        expires_in_days: u16,
    },
    /// Authorize one migration from a verified OIDC subject to an existing account.
    /// Run from the control plane; read the verified subject, user ID, reason and operator key as JSON on stdin.
    AuthorizeOidcMigration,
    /// Generate a new random Base64 installation encryption key.
    GenerateEncryptionKey,
}

#[derive(Debug, Subcommand)]
pub enum DatabaseCommand {
    /// Apply all built-in schema migrations and verify the installation identity.
    Migrate,
    /// Export an installation-bound SQLite snapshot as unencrypted JSON. Retained API keys are plaintext.
    ///
    /// Protect the entire file. Injection values, webhook signing secrets and workspace SSH
    /// private keys remain encrypted, but MWC_ENCRYPTION_KEY does not encrypt the snapshot.
    Export {
        #[arg(long)]
        output: PathBuf,
    },
    /// Import a snapshot into an empty PostgreSQL database.
    Import {
        #[arg(long)]
        input: PathBuf,
    },
    /// Copy the configured SQLite database into an empty PostgreSQL database.
    MigrateToPostgres {
        #[arg(long, env = "MWC_DESTINATION_DATABASE_URL", hide_env_values = true)]
        destination_url: String,
    },
}

pub async fn execute_database(
    database: &Database,
    command: DatabaseCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        DatabaseCommand::Migrate => {
            database.migrate().await?;
            println!(
                "database schema version {}",
                database.schema_version().await?
            );
        }
        DatabaseCommand::Export { output } => {
            let snapshot = database.export_snapshot(unix_timestamp()?).await?;
            write_snapshot(&output, &snapshot)?;
            println!(
                "Exported unencrypted JSON snapshot to {}. Retained API keys are plaintext. Protect this file.",
                output.display()
            );
        }
        DatabaseCommand::Import { input } => {
            let snapshot = read_snapshot(&input)?;
            database.import_snapshot(&snapshot).await?;
            println!("imported snapshot from {}", input.display());
        }
        DatabaseCommand::MigrateToPostgres { destination_url } => {
            let snapshot = database.export_snapshot(unix_timestamp()?).await?;
            let destination =
                Database::connect(&destination_url, database.installation_id().clone()).await?;
            destination.migrate().await?;
            destination.import_snapshot(&snapshot).await?;
            println!(
                "migrated installation {} from SQLite to PostgreSQL",
                database.installation_id()
            );
        }
    }
    Ok(())
}

fn write_snapshot(
    path: &PathBuf,
    snapshot: &crate::storage::DatabaseSnapshot,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    serde_json::to_writer_pretty(BufWriter::new(file), snapshot)?;
    Ok(())
}

fn read_snapshot(
    path: &PathBuf,
) -> Result<crate::storage::DatabaseSnapshot, Box<dyn std::error::Error>> {
    Ok(serde_json::from_reader(BufReader::new(
        std::fs::File::open(path)?,
    ))?)
}

pub async fn execute_admin(
    database: &Database,
    command: AdminCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        AdminCommand::CreateUser {
            display_name,
            token,
            system_admin,
            expires_in_days,
        } => {
            let now = unix_timestamp()?;
            let expires_at = now.saturating_add(i64::from(expires_in_days) * SECONDS_PER_DAY);
            let principal = database
                .create_user_with_initial_key(
                    &display_name,
                    &token,
                    system_admin,
                    ApiKeyScope::initial_key_defaults(system_admin),
                    expires_at,
                    now,
                )
                .await?;
            println!(
                "created user {} ({}); initial key expires at Unix timestamp {}",
                principal.user_id, principal.display_name, expires_at
            );
        }
        AdminCommand::AuthorizeOidcMigration => {
            let input: OidcMigrationInput = serde_json::from_reader(std::io::stdin().lock())?;
            let actor = database
                .authenticate(&input.operator_key)
                .await?
                .filter(oidc_migration_operator)
                .ok_or("OIDC migration requires an authenticated control-plane administrator")?;
            if input.subject.trim().is_empty() || input.reason.trim().is_empty() {
                return Err("OIDC subject and authorization reason are required".into());
            }
            if std::env::var("MWC_OIDC_ORIGIN")?.is_empty() {
                return Err("OIDC is not configured for this installation".into());
            }
            let issuer = std::env::var("MWC_OIDC_ISSUER")?;
            let now = unix_timestamp()?;
            if !database
                .oidc_authorize_migration(
                    &issuer,
                    &input.subject,
                    actor.user_id,
                    input.user_id,
                    &input.reason,
                    now,
                )
                .await?
            {
                return Err("OIDC subject or target already linked or pending, or target disabled or missing".into());
            }
            println!(
                "Authorized one OIDC migration for {} (expires in 24 hours)",
                input.user_id
            );
        }
        AdminCommand::GenerateEncryptionKey => {
            println!("{}", crate::crypto::EnvelopeCipher::generate_base64_key()?);
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct OidcMigrationInput {
    operator_key: String,
    user_id: uuid::Uuid,
    subject: String,
    reason: String,
}

fn oidc_migration_operator(actor: &Principal) -> bool {
    actor.may_manage_system() && actor.may_manage_api_keys() && !actor.has_template_restriction()
}

fn unix_timestamp() -> Result<i64, std::time::SystemTimeError> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(i64::try_from(seconds).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_limited_key_cannot_authorize_a_global_migration() {
        let mut actor = Principal {
            user_id: uuid::Uuid::now_v7(),
            display_name: "operator".to_owned(),
            system_admin: true,
            memberships: vec![],
            api_key_scopes: ApiKeyScope::initial_key_defaults(true),
            api_key_expires_at: None,
            allowed_template_ids: Some(vec![uuid::Uuid::now_v7()]),
        };
        assert!(!oidc_migration_operator(&actor));
        actor.allowed_template_ids = None;
        assert!(oidc_migration_operator(&actor));
    }
}
