use anyhow::Result;
use hr_core::{
    AbsenceSymbol, AnnualDocumentDownload, DocumentDownload, FixTarget, UserIdentity, WritePreview,
};
use std::collections::BTreeMap;

pub mod api;
pub mod attendance;
pub mod client;
pub mod config;
pub mod ontology;
pub mod payslip;
pub mod provider;
pub mod reports;

pub use config::Config;
pub use provider::HilanProvider;

pub fn build_provider(config: Config) -> Result<HilanProvider> {
    HilanProvider::new(config)
}

pub async fn build_authenticated_provider(config: Config) -> Result<HilanProvider> {
    let mut provider = build_provider(config)?;
    provider.client_mut().ensure_authenticated().await?;
    Ok(provider)
}

impl From<api::BootstrapInfo> for UserIdentity {
    fn from(value: api::BootstrapInfo) -> Self {
        Self {
            user_id: value.user_id,
            employee_id: value.employee_id.to_string(),
            display_name: value.name,
            is_manager: value.is_manager,
        }
    }
}

impl From<api::AbsenceSymbol> for AbsenceSymbol {
    fn from(value: api::AbsenceSymbol) -> Self {
        Self {
            id: value.id,
            name: value.name,
            display_name: value.display_name,
        }
    }
}

impl From<api::ErrorTask> for FixTarget {
    fn from(value: api::ErrorTask) -> Self {
        let api::ErrorTask {
            date,
            report_id,
            error_type,
        } = value;
        Self {
            date,
            issue_kind: None,
            provider_ref: format!("{report_id}:{error_type}"),
            metadata: BTreeMap::from([
                ("report_id".to_string(), report_id),
                ("error_type".to_string(), error_type),
            ]),
        }
    }
}

impl From<client::PayslipDownload> for DocumentDownload {
    fn from(value: client::PayslipDownload) -> Self {
        Self {
            month: value.month,
            path: value.path,
            size_bytes: value.size_bytes,
        }
    }
}

impl From<client::Form106Download> for AnnualDocumentDownload {
    fn from(value: client::Form106Download) -> Self {
        Self {
            year: value.year,
            path: value.path,
            size_bytes: value.size_bytes,
        }
    }
}

impl From<attendance::SubmitPreview> for WritePreview {
    fn from(value: attendance::SubmitPreview) -> Self {
        Self {
            executed: value.executed,
            summary: if value.executed {
                "executed".to_string()
            } else {
                "dry_run".to_string()
            },
            day: value.day,
            provider_debug: Some(serde_json::json!({
                "url": value.url,
                "button_name": value.button_name,
                "button_value": value.button_value,
                "employee_id": value.employee_id,
                "payload_display": value.payload_display,
                "project": value.resolved_project,
                "project_id": value.resolved_project_id,
            })),
        }
    }
}
