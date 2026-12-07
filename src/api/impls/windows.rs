use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};

use super::ApiImpl;
use crate::cfg::ConfigManager;
use crate::orchestrator::OrchestratorError;
use crate::sandbox::publish_captured;
use crate::sandbox::stratovirt::WindowsSandboxBuildSpec;
use crate::snapshot::{
    CommandContext, SnapshotAlias, SnapshotId, SnapshotPublishMetadata, SnapshotPublishSource,
    SnapshotRuntimeVersions,
};
use crate::types::SandboxId;
use crate::virtualization::VirtualizationMode;
use crate::volume::{VolumeMode, DEFAULT_VOLUME_SIZE_MB};
use agentenv_http_server::models;

pub(crate) fn router<I: AsRef<ApiImpl> + Clone + Send + Sync + 'static>(state: I) -> Router {
    Router::new()
        .route("/templates/windows/import", post(import::<I>))
        .route("/volumes/windows", post(create_volume::<I>))
        .route(
            "/sandboxes/{sandbox_id}/disk-snapshots",
            post(disk_snapshot::<I>),
        )
        .route(
            "/templates/{template_id}/requirements",
            get(requirements::<I>),
        )
        .with_state(state)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewWindowsVolume {
    name: String,
    mode: String,
    from_volume: Option<String>,
    #[serde(rename = "sizeMB")]
    size_mb: Option<u64>,
}

async fn create_volume<I: AsRef<ApiImpl>>(
    State(state): State<I>,
    Json(request): Json<NewWindowsVolume>,
) -> Response {
    let mode = match request.mode.as_str() {
        "exclusive" => VolumeMode::Exclusive,
        "ro" => VolumeMode::ReadOnly,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "volume mode must be exclusive or ro",
            )
        }
    };
    match state
        .as_ref()
        .volume_manager
        .create_ntfs(
            request.name,
            mode,
            request.from_volume,
            request.size_mb.unwrap_or(DEFAULT_VOLUME_SIZE_MB),
        )
        .await
    {
        Ok(volume) => (StatusCode::CREATED, Json(models::Volume::from(volume))).into_response(),
        Err(err) => {
            let (code, body) = super::volumes::error_response(err);
            (
                StatusCode::from_u16(code as u16).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(body),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportTemplate {
    #[serde(rename = "sourceTemplateID", alias = "sourceTemplateId")]
    source_template_id: String,
    alias: Option<String>,
}

async fn disk_snapshot<I: AsRef<ApiImpl>>(
    State(state): State<I>,
    Path(id): Path<String>,
    Json(request): Json<models::SandboxSnapshotRequest>,
) -> Response {
    let Ok(sandbox_id) = SandboxId::parse_str(&id) else {
        return error(StatusCode::NOT_FOUND, format!("sandbox {id} was not found"));
    };
    let alias = match request
        .name
        .as_deref()
        .map(SnapshotAlias::parse)
        .transpose()
    {
        Ok(alias) => alias,
        Err(err) => return error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let api = state.as_ref();
    let capture = match api.orchestrator.capture_disk_snapshot(sandbox_id).await {
        Ok(capture) => capture,
        Err(err @ OrchestratorError::SandboxNotFound(_)) => {
            return error(StatusCode::NOT_FOUND, err.to_string());
        }
        Err(err @ OrchestratorError::InvalidSandboxState { .. }) => {
            return error(StatusCode::CONFLICT, err.to_string());
        }
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    let metadata = capture.metadata;
    let volume_snapshots = match super::sandbox::snapshot_sandbox_volumes(api, &metadata).await {
        Ok(snapshots) => snapshots,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err.message),
    };
    match publish_captured(
        &api.snapshot_manager,
        SnapshotPublishMetadata {
            id: SnapshotId::generate(),
            alias,
            source: SnapshotPublishSource::Sandbox {
                source_sandbox_id: metadata.id.to_string(),
                source_sandbox_metadata: metadata.user_metadata,
            },
            context: metadata.context,
            startup: None,
            resources: metadata.resources,
            runtime_versions: metadata.runtime_versions,
            virtualization_mode: metadata.virtualization_mode,
            image_configs: metadata.image_configs,
            volume_snapshots,
            custom_extension_params: None,
        },
        capture.captured_snapshot,
    )
    .await
    {
        Ok(record) => (
            StatusCode::CREATED,
            Json(models::SnapshotInfo::from(record)),
        )
            .into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn import<I: AsRef<ApiImpl>>(
    State(state): State<I>,
    Json(request): Json<ImportTemplate>,
) -> Response {
    let cfg = ConfigManager::global_config();
    let Some(stratovirt) = &cfg.stratovirt else {
        return error(
            StatusCode::BAD_REQUEST,
            "this node has no StratoVirt templates",
        );
    };
    let Some(template) = stratovirt.templates.get(&request.source_template_id) else {
        return error(
            StatusCode::NOT_FOUND,
            "unknown node-configured Windows template",
        );
    };
    let alias = match request
        .alias
        .as_deref()
        .map(SnapshotAlias::parse)
        .transpose()
    {
        Ok(alias) => alias,
        Err(err) => return error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let spec = match WindowsSandboxBuildSpec::new(stratovirt.binary.clone(), template.clone()) {
        Ok(spec) => spec,
        Err(err) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("invalid Windows template: {err:#}"),
            )
        }
    };
    let manager = state.as_ref().snapshot_manager.clone();
    let result = tokio::spawn(async move {
        let id = SnapshotId::generate();
        let (manifest, _disk_lock) = spec.import_manifest().await?;
        let metadata = SnapshotPublishMetadata {
            id,
            alias,
            source: SnapshotPublishSource::Template,
            context: CommandContext::default().with_workdir(r"C:\workspace"),
            startup: None,
            resources: spec.resources,
            runtime_versions: SnapshotRuntimeVersions::new(
                "windows".into(),
                String::new(),
                spec.envd_version().unwrap_or("0.0.0").into(),
                String::new(),
            ),
            virtualization_mode: VirtualizationMode::Kvm,
            image_configs: Default::default(),
            volume_snapshots: Vec::new(),
            custom_extension_params: None,
        };
        manager
            .publish(metadata, manifest, None)
            .await
            .map_err(anyhow::Error::from)
    })
    .await;
    match result {
        Ok(Ok(record)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "templateID": record.id })),
        )
            .into_response(),
        Ok(Err(err)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("publish Windows template: {err:#}"),
        ),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Requirements {
    backend: &'static str,
    architecture: &'static str,
    virtualization_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    firmware_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vmm_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_profile: Option<String>,
    node_local: bool,
    requires_ublk: bool,
    image_versions: crate::cfg::WindowsImageVersions,
}

async fn requirements<I: AsRef<ApiImpl>>(
    State(state): State<I>,
    Path(id): Path<String>,
) -> Response {
    let record = match state.as_ref().snapshot_manager.get(&id).await {
        Ok(record) => record,
        Err(err) => return error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };
    if let Some(record) = record {
        if let Some((windows, volumes)) = record.committed.and_then(|snapshot| {
            snapshot
                .windows
                .map(|windows| (windows, !snapshot.volume_snapshots.is_empty()))
        }) {
            return Json(Requirements {
                backend: "stratovirt",
                architecture: "aarch64",
                virtualization_mode: "kvm",
                firmware_digest: Some(windows.firmware_digest),
                vmm_digest: windows
                    .migration
                    .as_ref()
                    .map(|profile| profile.vmm_digest.clone()),
                cpu_profile: windows.migration.map(|profile| profile.cpu_profile),
                node_local: false,
                requires_ublk: volumes
                    || windows.disk_format == crate::cfg::WindowsDiskFormat::Overlaybd,
                image_versions: windows.image_versions,
            })
            .into_response();
        }
        return Json(serde_json::json!({ "backend": "firecracker" })).into_response();
    }
    if let Some(template) = ConfigManager::global_config()
        .stratovirt
        .as_ref()
        .and_then(|cfg| cfg.templates.get(&id))
    {
        return Json(Requirements {
            backend: "stratovirt",
            architecture: "aarch64",
            virtualization_mode: "kvm",
            firmware_digest: None,
            vmm_digest: None,
            cpu_profile: None,
            node_local: true,
            requires_ublk: template.disk_format == crate::cfg::WindowsDiskFormat::Overlaybd,
            image_versions: template.image_versions.clone(),
        })
        .into_response();
    }
    error(StatusCode::NOT_FOUND, "unknown template")
}

fn error(status: StatusCode, reason: impl Into<String>) -> Response {
    (status, Json(ApiImpl::error(status.as_u16().into(), reason))).into_response()
}
