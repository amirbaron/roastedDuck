//! Named parameters for binding CREATE SECRET and enumerating provider
//! metadata. Introspection never resolves credentials or loads extensions.

use super::{LogicalType, SecretManager, postgres};

const AZURE_PROVIDERS: &[(&str, &[&str])] = &[
    ("config", &["connection_string"]),
    ("credential_chain", &["chain"]),
    ("managed_identity", &["client_id", "object_id", "resource_id"]),
    (
        "service_principal",
        &[
            "tenant_id",
            "client_id",
            "client_secret",
            "client_certificate_path",
        ],
    ),
    ("access_token", &["access_token"]),
];

#[derive(Default)]
pub(crate) struct Parameters(Vec<(&'static str, LogicalType)>);

impl Parameters {
    fn add(&mut self, names: &[&'static str], ty: &LogicalType) {
        self.0.extend(names.iter().map(|&name| (name, ty.clone())));
    }

    fn strings(&mut self, names: &[&'static str]) {
        self.add(names, &LogicalType::VARCHAR);
    }

    pub(crate) fn get(&self, name: &str) -> Option<&LogicalType> {
        self.0.iter().find(|(key, _)| *key == name).map(|(_, ty)| ty)
    }

    pub(crate) fn new(kind: &str, provider: &str) -> Self {
        let mut params = Self::default();
        let headers = || LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
        match (kind, provider) {
            ("http", "config" | "env") => {
                params.add(&["verify_ssl"], &LogicalType::BOOLEAN);
                params.strings(&["http_proxy", "http_proxy_password", "http_proxy_username"]);
                params.add(&["extra_http_headers"], &headers());
                params.strings(&["bearer_token"]);
            }
            ("postgres", "config") => {
                params.strings(postgres::CONNECTION_OPTIONS);
                params.strings(&["uri", "aws_rds_secret", "database", "hostname", "username"]);
                params.add(&["aws_rds_token_max_age_seconds"], &LogicalType::UBIGINT);
            }
            ("quack", "config") => {
                params.strings(&["token", "ssl_fingerprint"]);
                params.add(&["extra_http_headers"], &headers());
            }
            ("azure", _) => {
                if let Some((_, specific)) = AZURE_PROVIDERS.iter().find(|(key, _)| *key == provider) {
                    params.strings(&[
                        "account_name",
                        "endpoint",
                        "http_proxy",
                        "proxy_user_name",
                        "proxy_password",
                    ]);
                    params.strings(specific);
                }
            }
            ("huggingface", "config") => params.strings(&["token"]),
            ("s3" | "aws" | "r2" | "gcs" | "rds", "config" | "credential_chain") => {
                params.strings(&[
                    "key_id",
                    "secret",
                    "region",
                    "session_token",
                    "endpoint",
                    "url_style",
                    "refresh",
                    "http_proxy",
                    "http_proxy_password",
                    "http_proxy_username",
                ]);
                params.add(&["use_ssl", "url_compatibility_mode"], &LogicalType::BOOLEAN);
                if kind == "r2" {
                    params.strings(&["account_id"]);
                }
                if provider == "config" {
                    params.strings(&["kms_key_id"]);
                    params.add(&["verify_ssl", "requester_pays"], &LogicalType::BOOLEAN);
                    params.add(&["extra_http_headers", "refresh_info"], &headers());
                    match kind {
                        "s3" => params.strings(&["sse_c_key"]),
                        "gcs" => params.strings(&["bearer_token", "user_project"]),
                        _ => {}
                    }
                } else {
                    params.strings(&[
                        "assume_role_arn",
                        "external_id",
                        "web_identity_token_file",
                        "session_name",
                        "chain",
                        "profile",
                        "validation",
                    ]);
                    if kind != "rds" {
                        params.strings(&["kms_key_id"]);
                    }
                    if kind == "s3" {
                        params.strings(&["sse_c_key"]);
                    }
                    if kind == "rds" {
                        params.strings(&["rds_user", "rds_host", "rds_port", "rds_template_secret_name"]);
                    }
                }
            }
            _ => {}
        }
        params
    }
}

pub(crate) struct Parameter {
    pub kind: &'static str,
    pub provider: &'static str,
    pub name: &'static str,
    pub ty: LogicalType,
}

impl SecretManager {
    /// Enumerate registered functions even when their type belongs to a
    /// separate extension, as in `SecretManager::AllSecretFunctions`.
    pub(crate) fn parameters(&self) -> Vec<Parameter> {
        let mut rows = Vec::new();
        let mut add = |kind, provider| {
            rows.extend(
                Parameters::new(kind, provider)
                    .0
                    .into_iter()
                    .map(|(name, ty)| Parameter {
                        kind,
                        provider,
                        name,
                        ty,
                    }),
            );
        };
        add("http", "config");
        add("http", "env");
        let state = self.lock();
        if state.postgres_registered {
            add("postgres", "config");
        }
        if state.quack_registered {
            add("quack", "config");
        }
        if state.azure_registered {
            for &(provider, _) in AZURE_PROVIDERS {
                add("azure", provider);
            }
        }
        if state.httpfs_registered {
            for kind in ["s3", "aws", "r2", "gcs", "huggingface"] {
                add(kind, "config");
            }
        }
        if state.aws_defaults.is_some() {
            for kind in ["s3", "aws", "r2", "gcs", "rds"] {
                add(kind, "credential_chain");
            }
        }
        rows
    }
}
