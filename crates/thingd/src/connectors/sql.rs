//! TLS and address settings for SQL connectors.

use std::net::IpAddr;
use std::sync::Arc;

use crate::{
    ThingdError, ThingdResult,
    connector::{ConnectorAuth, SslMode},
};
use sqlx::mysql::{MySqlConnectOptions, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgSslMode};

/// Trusted connection settings for PostgreSQL and MySQL connectors.
///
/// Connections always verify the server certificate and hostname. An optional
/// CA bundle can be supplied by the operator. Sidecars can also pin a resolved
/// address while retaining the original hostname for TLS verification.
#[derive(Debug, Clone, Default)]
pub struct SqlConnectionSecurity {
    pinned_address: Option<IpAddr>,
    ca_pem: Option<Arc<[u8]>>,
}

impl SqlConnectionSecurity {
    /// Use the supplied PEM certificate authorities for verification.
    #[must_use]
    pub fn with_ca_pem(mut self, pem: Vec<u8>) -> Self {
        self.ca_pem = Some(pem.into());
        self
    }

    /// Connect to this address while verifying the original hostname.
    #[must_use]
    pub const fn with_pinned_address(mut self, address: IpAddr) -> Self {
        self.pinned_address = Some(address);
        self
    }

    fn validate(auth: &ConnectorAuth) -> ThingdResult<()> {
        if auth.ssl_mode == SslMode::Disable {
            return Err(ThingdError::Storage(
                "SQL connectors require verified TLS".into(),
            ));
        }
        if auth.host.is_empty()
            || auth
                .host
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
            || auth.host.contains(['/', '\\', '@', '?', '#'])
        {
            return Err(ThingdError::Storage("Invalid SQL connector host".into()));
        }
        Ok(())
    }

    pub(crate) fn postgres(&self, auth: &ConnectorAuth) -> ThingdResult<PgConnectOptions> {
        Self::validate(auth)?;
        let mut options = PgConnectOptions::new_without_pgpass()
            .host(&auth.host)
            .port(auth.port)
            .username(&auth.username)
            .password(&auth.password)
            .database(&auth.database)
            .ssl_mode(PgSslMode::VerifyFull);
        if let Some(address) = self.pinned_address {
            options = options.hostaddr(address);
        }
        if let Some(pem) = &self.ca_pem {
            options = options.ssl_root_cert_from_pem(pem.to_vec());
        }
        Ok(options)
    }

    pub(crate) fn mysql(&self, auth: &ConnectorAuth) -> ThingdResult<MySqlConnectOptions> {
        Self::validate(auth)?;
        let mut options = MySqlConnectOptions::new()
            .host(
                &self
                    .pinned_address
                    .map_or_else(|| auth.host.clone(), |ip| ip.to_string()),
            )
            .tls_sni_servername(&auth.host)
            .port(auth.port)
            .username(&auth.username)
            .password(&auth.password)
            .database(&auth.database)
            .ssl_mode(MySqlSslMode::VerifyIdentity);
        if let Some(pem) = &self.ca_pem {
            options = options.ssl_ca_from_pem(pem.to_vec());
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(mode: SslMode) -> ConnectorAuth {
        ConnectorAuth {
            username: "user".into(),
            password: "secret".into(),
            host: "db.example.com".into(),
            port: 5432,
            database: "db".into(),
            ssl_mode: mode,
        }
    }

    #[test]
    fn rejects_disabled_tls_and_invalid_hosts() {
        let security = SqlConnectionSecurity::default();
        assert!(security.postgres(&auth(SslMode::Disable)).is_err());
        assert!(security.mysql(&auth(SslMode::Disable)).is_err());
        let mut invalid = auth(SslMode::Require);
        invalid.host = "/tmp/socket".into();
        assert!(security.postgres(&invalid).is_err());
        assert!(security.mysql(&invalid).is_err());
    }

    #[test]
    fn builds_verified_options_with_a_pinned_address() {
        let security = SqlConnectionSecurity::default()
            .with_pinned_address("192.0.2.1".parse().unwrap())
            .with_ca_pem(b"test ca".to_vec());
        assert!(security.postgres(&auth(SslMode::Prefer)).is_ok());
        assert!(security.mysql(&auth(SslMode::Require)).is_ok());
    }

    // These tests require a local TLS-enabled database and its CA. The server
    // certificate must identify THINGD_TEST_SQL_HOST (default localhost).
    fn verify_live_tls(mysql: bool) {
        use crate::connector::{Connector, ConnectorConfig};
        use crate::connectors::{MysqlConnector, PostgresConnector};
        use sqlx::Connection;

        let host = std::env::var("THINGD_TEST_SQL_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("THINGD_TEST_SQL_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let ca = std::fs::read(std::env::var("THINGD_TEST_SQL_CA").unwrap()).unwrap();
        let other_ca =
            std::fs::read(std::env::var("THINGD_TEST_SQL_UNTRUSTED_CA").unwrap()).unwrap();
        let address = std::env::var("THINGD_TEST_SQL_ADDRESS")
            .unwrap_or_else(|_| "127.0.0.1".into())
            .parse()
            .unwrap();
        let mut auth = ConnectorAuth {
            username: std::env::var("THINGD_TEST_SQL_USER").unwrap(),
            password: std::env::var("THINGD_TEST_SQL_PASSWORD").unwrap(),
            host,
            port,
            database: std::env::var("THINGD_TEST_SQL_DATABASE").unwrap(),
            ssl_mode: SslMode::Require,
        };
        let security = SqlConnectionSecurity::default()
            .with_pinned_address(address)
            .with_ca_pem(ca);
        let untrusted = SqlConnectionSecurity::default()
            .with_pinned_address(address)
            .with_ca_pem(other_ca);
        let config = ConnectorConfig {
            auth: Some(auth.clone()),
            query: Some("SELECT 1 AS value".into()),
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            if mysql {
                let options = security.mysql(&auth).unwrap();
                let connection = sqlx::MySqlConnection::connect_with(&options).await.unwrap();
                connection.close().await.unwrap();
                assert!(
                    sqlx::MySqlConnection::connect_with(&untrusted.mysql(&auth).unwrap())
                        .await
                        .is_err()
                );
                auth.host = "wrong-host.invalid".into();
                assert!(
                    sqlx::MySqlConnection::connect_with(&security.mysql(&auth).unwrap())
                        .await
                        .is_err()
                );
            } else {
                let options = security.postgres(&auth).unwrap();
                let connection = sqlx::PgConnection::connect_with(&options).await.unwrap();
                connection.close().await.unwrap();
                assert!(
                    sqlx::PgConnection::connect_with(&untrusted.postgres(&auth).unwrap())
                        .await
                        .is_err()
                );
                auth.host = "wrong-host.invalid".into();
                assert!(
                    sqlx::PgConnection::connect_with(&security.postgres(&auth).unwrap())
                        .await
                        .is_err()
                );
            }
        });
        drop(runtime);
        let connector: Box<dyn Connector> = if mysql {
            Box::new(MysqlConnector::with_security(security))
        } else {
            Box::new(PostgresConnector::with_security(security))
        };
        connector.list_tables(&config).unwrap();
        assert!(connector.pull(&config).unwrap().next().unwrap().is_ok());
    }

    #[test]
    #[ignore = "requires a local TLS-enabled PostgreSQL server"]
    fn postgres_live_tls_verifies_ca_and_hostname() {
        verify_live_tls(false);
    }

    #[test]
    #[ignore = "requires a local TLS-enabled MySQL server"]
    fn mysql_live_tls_verifies_ca_and_hostname() {
        verify_live_tls(true);
    }
}
