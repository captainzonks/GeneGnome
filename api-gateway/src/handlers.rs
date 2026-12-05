// ==============================================================================
// handlers.rs - API Request Handlers
// ==============================================================================
// Description: HTTP request handlers for genetics API endpoints
// Author: Matt Barham
// Created: 2025-11-06
// Modified: 2026-12-04
// Version: 1.2.1
// ==============================================================================

use axum::{
    Json,
    extract::{
        Multipart, Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use futures_util::sink::SinkExt;
use redis::Commands;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    attempts::{self, Scope},
    // PUBLIC PLATFORM: No authentication middleware needed
    db,
    error::AppError,
    models::*,
    queue::{JobPayload, JobQueue},
    security::{
        generate_download_password, generate_recovery_codes, hash_password,
        normalize_recovery_code, verify_password,
    },
    state::AppState,
    validator::FileValidator,
};

/// Name an uploaded score table is saved under in the job's upload directory
const PGS_UPLOAD_NAME: &str = "scores.txt";

/// Root endpoint - API information
pub async fn root() -> Json<ApiInfoResponse> {
    Json(ApiInfoResponse {
        service: "Genetics API Gateway",
        version: env!("CARGO_PKG_VERSION"),
        endpoints: vec![
            "/health - Health check",
            "/ready - Readiness check",
            "/api/genetics/jobs - Submit job (POST)",
            "/api/genetics/jobs/{job_id} - Get status (GET) or delete (DELETE)",
            "/api/genetics/jobs/{job_id}/ws - WebSocket progress updates",
            "/api/genetics/results/{job_id} - Download results (GET)",
            "/api/genetics/upload/chunks - Upload file chunk (POST, for files >50MB)",
            "/api/genetics/upload/finalize - Finalize chunked upload (POST)",
        ],
    })
}

/// Health check endpoint
pub async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        timestamp: Utc::now(),
    })
}

/// Readiness check endpoint
pub async fn readiness_check(State(state): State<AppState>) -> impl IntoResponse {
    // Check database connection
    let db_ready = sqlx::query("SELECT 1")
        .fetch_one(state.db_pool())
        .await
        .is_ok();

    // Check Redis connection
    let redis_ready = state.redis_client().get_connection().is_ok();

    // Check encrypted volume exists
    let volume_ready = state.encrypted_volume_path().exists();

    let ready = db_ready && redis_ready && volume_ready;

    let response = ReadinessResponse {
        ready,
        database: db_ready,
        redis: redis_ready,
        encrypted_volume: volume_ready,
    };

    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (status, Json(response))
}

/// Submit job endpoint (file upload)
pub async fn submit_job(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<JobSubmitResponse>, AppError> {
    info!("Received job submission request");

    // Initialize file validator
    let validator = FileValidator::new();

    // Generate job ID
    let job_id = Uuid::new_v4();

    // Create job-specific upload directory
    let job_upload_dir = state.upload_dir().join(job_id.to_string());
    tokio::fs::create_dir_all(&job_upload_dir)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create upload directory: {}", e)))?;

    let mut genome_file: Option<PathBuf> = None;
    let mut vcf_files: Vec<PathBuf> = Vec::new();
    let mut output_formats = Vec::new(); // Defaulted below if none are requested
    let mut quality_threshold = QualityThreshold::default(); // Default R² ≥ 0.9
    let mut user_email: Option<String> = None; // REQUIRED: Email for job ownership and notifications
    let mut vcf_format = "merged".to_string(); // Default to merged VCF

    // Process multipart form fields
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("Failed to read multipart field: {}", e)))?
    {
        let name = field.name().unwrap_or("").to_string();

        match name.as_str() {
            "genome_file" => {
                let filename = field.file_name().unwrap_or("genome.txt").to_string();
                let data = field.bytes().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read genome file: {}", e))
                })?;

                // SECURITY: Validate file before writing to disk
                let validated = validator
                    .validate_upload(&filename, &data, "genome")
                    .map_err(|e| AppError::BadRequest(format!("Invalid genome file: {}", e)))?;

                info!(
                    "Genome file validated: {} ({} bytes, SHA256: {})",
                    validated.safe_name,
                    validated.size,
                    &validated.hash_sha256[..16]
                );

                // Save file using sanitized filename
                let file_path = job_upload_dir.join(&validated.safe_name);
                let mut file = tokio::fs::File::create(&file_path)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to create file: {}", e)))?;
                file.write_all(&data)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to write file: {}", e)))?;

                genome_file = Some(file_path);
                info!("Saved genome file: {}", validated.safe_name);
            }

            // The web form sends "vcf_files"
            "vcf_file" | "vcf_files" => {
                let filename = field.file_name().unwrap_or("chr.vcf.gz").to_string();
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("Failed to read VCF file: {}", e)))?;

                // SECURITY: Validate file before writing to disk
                let validated = validator
                    .validate_upload(&filename, &data, "vcf")
                    .map_err(|e| AppError::BadRequest(format!("Invalid VCF file: {}", e)))?;

                info!(
                    "VCF file validated: {} ({} bytes, SHA256: {})",
                    validated.safe_name,
                    validated.size,
                    &validated.hash_sha256[..16]
                );

                // Save file using sanitized filename
                let file_path = job_upload_dir.join(&validated.safe_name);
                let mut file = tokio::fs::File::create(&file_path)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to create file: {}", e)))?;
                file.write_all(&data)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to write file: {}", e)))?;

                vcf_files.push(file_path);
                info!("Saved VCF file: {}", validated.safe_name);
            }

            "pgs_file" => {
                let filename = field.file_name().unwrap_or("scores.txt").to_string();
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("Failed to read PGS file: {}", e)))?;

                // SECURITY: Validate file before writing to disk
                let validated = validator
                    .validate_upload(&filename, &data, "pgs")
                    .map_err(|e| AppError::BadRequest(format!("Invalid PGS file: {}", e)))?;

                info!(
                    "PGS file validated: {} ({} bytes, SHA256: {})",
                    validated.safe_name,
                    validated.size,
                    &validated.hash_sha256[..16]
                );

                // Fixed name: the worker identifies the score table by it,
                // whatever the user's file was called.
                let file_path = job_upload_dir.join(PGS_UPLOAD_NAME);
                let mut file = tokio::fs::File::create(&file_path)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to create file: {}", e)))?;
                file.write_all(&data)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed to write file: {}", e)))?;

                info!("Saved PGS file: {}", validated.safe_name);
            }

            "output_formats" => {
                let data = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read output formats: {}", e))
                })?;

                // Parse format value (can be single format or comma-separated)
                let formats: Vec<OutputFormat> = data
                    .split(',')
                    .filter_map(|s| match s.trim().to_lowercase().as_str() {
                        "parquet" => Some(OutputFormat::Parquet),
                        "sqlite" => Some(OutputFormat::Sqlite),
                        "vcf" => Some(OutputFormat::Vcf),
                        _ => None,
                    })
                    .collect();

                // Accumulate formats (multiple fields with same name)
                output_formats.extend(formats);
            }

            "quality_threshold" => {
                let data = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read quality threshold: {}", e))
                })?;

                // Parse quality threshold value
                quality_threshold = match data.trim().to_lowercase().as_str() {
                    "none" => QualityThreshold::None,
                    "r080" | "0.8" => QualityThreshold::R080,
                    "r090" | "0.9" => QualityThreshold::R090,
                    _ => {
                        warn!("Unknown quality threshold '{}', using default (r090)", data);
                        QualityThreshold::R090
                    }
                };
            }

            "user_email" => {
                let email = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read user email: {}", e))
                })?;

                // Basic email validation
                if !email.trim().is_empty() && email.contains('@') {
                    user_email = Some(email.trim().to_string());
                    info!(
                        "Job {} will send download notification to {}",
                        job_id,
                        email.trim()
                    );
                } else {
                    warn!("Invalid email provided: {}", email);
                }
            }

            "vcf_format" => {
                let format = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read VCF format: {}", e))
                })?;

                // Validate and store VCF format preference
                vcf_format = match format.trim().to_lowercase().as_str() {
                    "merged" => "merged".to_string(),
                    "per_chromosome" => "per_chromosome".to_string(),
                    _ => {
                        warn!("Unknown VCF format '{}', using default (merged)", format);
                        "merged".to_string()
                    }
                };
                info!("Job {} VCF format preference: {}", job_id, vcf_format);
            }

            _ => {
                warn!("Unknown multipart field: {}", name);
            }
        }
    }

    // Deduplicate formats (in case same format sent multiple times)
    output_formats.sort();
    output_formats.dedup();

    // Default to Parquet + VCF if no formats specified
    if output_formats.is_empty() {
        output_formats.push(OutputFormat::Parquet);
        output_formats.push(OutputFormat::Vcf);
    }

    info!("Job output formats: {:?}", output_formats);
    info!("Job quality threshold: {:?}", quality_threshold);

    // Validate required files
    let _genome_file =
        genome_file.ok_or_else(|| AppError::BadRequest("Missing genome_file".to_string()))?;

    if vcf_files.is_empty() {
        return Err(AppError::BadRequest("Missing vcf_file(s)".to_string()));
    }

    // PUBLIC PLATFORM: Require email for job ownership and notifications
    let user_email = user_email.ok_or_else(|| {
        AppError::BadRequest("Email address is required for job submission".to_string())
    })?;

    // Create job in database with VCF format metadata
    let created_at = Utc::now();
    let metadata = serde_json::json!({
        "vcf_format": vcf_format
    });

    // PUBLIC PLATFORM: no login session - the requester's own email becomes
    // the row's owner, so it doubles as the RLS context for this insert
    // rather than being derived from any auth token.
    let mut tx = db::scoped_tx_for_user(state.db_pool(), &user_email).await?;
    sqlx::query(
        "INSERT INTO genetics_jobs (id, user_id, status, created_at, metadata) VALUES ($1, $2, $3, $4, $5)"
    )
    .bind(job_id)
    .bind(&user_email)
    .bind("pending")
    .bind(created_at)
    .bind(&metadata)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Failed to create job in database: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit job creation: {}", e)))?;

    // Generate recovery codes (CPU-intensive: 8 Argon2id hashes)
    let (plaintext_codes, hashed_codes) = tokio::task::spawn_blocking(generate_recovery_codes)
        .await
        .map_err(|e| AppError::Internal(format!("Recovery code generation task failed: {}", e)))?
        .map_err(|e| AppError::Internal(format!("Failed to generate recovery codes: {}", e)))?;

    // Store hashed recovery codes in database (genetics_recovery_codes has no
    // RLS policy - it's keyed by job_id, not user_id - so no context needed)
    for hash in &hashed_codes {
        sqlx::query(
            "INSERT INTO genetics.genetics_recovery_codes (job_id, code_hash) VALUES ($1, $2)",
        )
        .bind(job_id)
        .bind(hash)
        .execute(state.db_pool())
        .await
        .map_err(|e| AppError::Internal(format!("Failed to store recovery code: {}", e)))?;
    }

    info!(
        "Generated {} recovery codes for job {}",
        plaintext_codes.len(),
        job_id
    );

    // Create results directory for job
    let job_results_dir = state.results_dir().join(job_id.to_string());
    tokio::fs::create_dir_all(&job_results_dir)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create results directory: {}", e)))?;

    // Enqueue job
    let job_queue = JobQueue::new(state.redis_client().clone());
    let payload = JobPayload {
        job_id,
        user_id: user_email.clone(), // PUBLIC PLATFORM: Email is the user identifier
        user_email: Some(user_email.clone()), // Also store in email field for notifications
        upload_dir: job_upload_dir.to_string_lossy().to_string(),
        output_dir: job_results_dir.to_string_lossy().to_string(),
        output_formats: output_formats.clone(),
        quality_threshold,
        chunked_upload: false, // Phase 7.1: Standard upload, no reassembly needed
        upload_session_id: None, // Phase 7.1: Only for chunked uploads
    };

    job_queue
        .enqueue(&payload)
        .map_err(|e| AppError::Internal(format!("Failed to enqueue job: {}", e)))?;

    info!("Job {} queued successfully", job_id);

    Ok(Json(JobSubmitResponse {
        job_id,
        status: JobStatus::Queued,
        created_at,
        estimated_completion: None,
        recovery_codes: Some(plaintext_codes),
    }))
}

/// Get job status endpoint
pub async fn get_job_status(
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
) -> Result<Json<JobStatusResponse>, AppError> {
    // PUBLIC PLATFORM: Anyone with job_id can check status (no authentication
    // required) - job_id is itself the capability. RLS is still enforced as
    // defense in depth: resolving the owner and scoping the transaction to
    // it means a bug elsewhere in this handler can't leak another job.
    let (mut tx, _owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;

    let job = sqlx::query_as::<_, (uuid::Uuid, String, chrono::DateTime<Utc>, Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>, Option<String>)>(
        "SELECT id, status, created_at, started_at, completed_at, error_message FROM genetics_jobs WHERE id = $1"
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?
    .ok_or(AppError::NotFound)?;

    let (job_id_db, status_str, created_at_db, started_at_db, completed_at_db, error_message_db) =
        job;

    let status = job_status_from_db(&status_str);

    // Calculate progress (simplified)
    let progress = match status {
        JobStatus::Queued => 0.0,
        JobStatus::Processing => 50.0, // TODO: Get actual progress from Redis
        JobStatus::Complete => 100.0,
        JobStatus::Failed => 0.0,
    };

    let file_names: Vec<String> =
        sqlx::query_scalar("SELECT file_name FROM genetics_files WHERE job_id = $1")
            .bind(job_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;
    let output_formats = output_format_names(file_names.iter().map(String::as_str));

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    Ok(Json(JobStatusResponse {
        job_id: job_id_db,
        status,
        progress,
        created_at: created_at_db,
        started_at: started_at_db,
        completed_at: completed_at_db,
        error_message: error_message_db,
        output_formats,
        files: JobFiles {
            genome_file: "genome.txt".to_string(),
            vcf_files: vec!["chr1-22.vcf.gz".to_string()],
            pgs_file: "scores.txt".to_string(),
        },
    }))
}

/// Map the status stored in the database to the API's status
fn job_status_from_db(status: &str) -> JobStatus {
    match status {
        "processing" => JobStatus::Processing,
        "completed" => JobStatus::Complete,
        "failed" => JobStatus::Failed,
        _ => JobStatus::Queued,
    }
}

/// The output formats present among a job's result files, sorted. Other files,
/// such as the polygenic score table, belong to no format.
fn output_format_names<'a>(file_names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let formats: BTreeSet<&str> = file_names
        .into_iter()
        .filter_map(|name| {
            [
                (".parquet", "parquet"),
                (".db", "sqlite"),
                (".vcf.gz", "vcf"),
            ]
            .into_iter()
            .find_map(|(suffix, format)| name.ends_with(suffix).then_some(format))
        })
        .collect();
    formats.into_iter().map(String::from).collect()
}

/// Delete job endpoint
pub async fn delete_job(
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    info!("Deleting job {}", job_id);

    // PUBLIC PLATFORM: Anyone with job_id can delete (no authentication
    // required) - job_id is itself the capability. scoped_tx_for_job
    // resolves the owner and returns NotFound before we ever attempt the
    // delete if the job doesn't exist.
    let (mut tx, _owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;

    // Once a job has completed, its results are protected by a download
    // password - bare job_id knowledge should not outrank that password
    // for destroying the results too. Jobs that never reached "completed"
    // (queued/processing/failed) have no results yet, so job_id-only
    // deletion remains fine there (this is what the browser's own
    // auto-cleanup-on-failure flow relies on).
    let status: String = sqlx::query_scalar("SELECT status FROM genetics_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;

    if status == "completed" {
        return Err(AppError::BadRequest(
            "Completed jobs require recovery-code deletion via POST /jobs/{job_id}/delete"
                .to_string(),
        ));
    }

    let result = sqlx::query("DELETE FROM genetics_jobs WHERE id = $1")
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit deletion: {}", e)))?;

    // Delete from Redis
    let job_queue = JobQueue::new(state.redis_client().clone());
    job_queue
        .delete_job(job_id)
        .map_err(|e| AppError::Internal(format!("Failed to delete from Redis: {}", e)))?;

    // Delete files from encrypted volume
    let encrypted_volume = state.encrypted_volume_path();
    let upload_dir = encrypted_volume.join("uploads").join(job_id.to_string());
    let results_dir = encrypted_volume.join("results").join(job_id.to_string());

    // Remove upload directory if it exists
    if upload_dir.exists() {
        tokio::fs::remove_dir_all(&upload_dir).await.map_err(|e| {
            warn!("Failed to delete upload directory {:?}: {}", upload_dir, e);
            AppError::Internal(format!("Failed to delete upload directory: {}", e))
        })?;
        info!("Deleted upload directory: {:?}", upload_dir);
    }

    // Remove results directory if it exists
    if results_dir.exists() {
        tokio::fs::remove_dir_all(&results_dir).await.map_err(|e| {
            warn!(
                "Failed to delete results directory {:?}: {}",
                results_dir, e
            );
            AppError::Internal(format!("Failed to delete results directory: {}", e))
        })?;
        info!("Deleted results directory: {:?}", results_dir);
    }

    info!(
        "Successfully deleted job {} and all associated files",
        job_id
    );
    Ok(StatusCode::NO_CONTENT)
}

/// WebSocket progress updates endpoint
pub async fn job_progress_ws(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
) -> Response {
    ws.on_upgrade(move |socket| handle_progress_socket(socket, state, job_id))
}

async fn handle_progress_socket(socket: WebSocket, state: AppState, job_id: Uuid) {
    use futures::stream::StreamExt;
    use tokio::sync::mpsc;

    info!("WebSocket connected for job {}", job_id);

    // Split socket into sender and receiver early so we can send initial state
    let (mut sender, mut receiver) = socket.split();

    // PUBLIC PLATFORM: No authentication required - anyone with job_id can watch progress
    // Query current job status from database and send immediately
    let status_query: Result<Option<(String,)>, AppError> =
        match db::scoped_tx_for_job(state.db_pool(), job_id).await {
            Ok((mut tx, _owner)) => {
                let result = sqlx::query_as::<_, (String,)>(
                    "SELECT status FROM genetics_jobs WHERE id = $1",
                )
                .bind(job_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Internal(format!("Database error: {}", e)));
                let _ = tx.commit().await;
                result
            }
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(e),
        };

    match status_query {
        Ok(Some((status,))) => {
            let initial_msg = serde_json::json!({
                "type": "status",
                "status": status,
                "message": format!("Current status: {}", status)
            });
            if let Ok(msg_str) = serde_json::to_string(&initial_msg) {
                let _ = sender.send(Message::Text(msg_str.into())).await;
            }
        }
        Ok(None) => {
            error!("Job {} not found", job_id);
            let error_msg = serde_json::json!({
                "type": "error",
                "error": "job_not_found",
                "message": "Job does not exist or has been deleted"
            });
            if let Ok(msg_str) = serde_json::to_string(&error_msg) {
                let _ = sender.send(Message::Text(msg_str.into())).await;
            }
            return;
        }
        Err(e) => {
            error!("Failed to query job status: {:?}", e);
            let error_msg = serde_json::json!({
                "type": "error",
                "error": "database_error",
                "message": "Failed to query job status"
            });
            if let Ok(msg_str) = serde_json::to_string(&error_msg) {
                let _ = sender.send(Message::Text(msg_str.into())).await;
            }
            return;
        }
    }

    // Get dedicated Redis connection for pub/sub
    let job_queue = JobQueue::new(state.redis_client().clone());
    let mut conn = match job_queue.create_pubsub_connection() {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to create pub/sub connection: {}", e);
            return;
        }
    };

    let channel = JobQueue::progress_channel(job_id);

    // Create channel for communicating between blocking Redis thread and async event loop
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    // Spawn blocking task to poll Redis pub/sub
    // This prevents the blocking get_message() from holding up the async event loop
    // We move conn into the closure and create pubsub inside to satisfy lifetime requirements
    let redis_handle = tokio::task::spawn_blocking(move || {
        let mut pubsub = conn.as_pubsub();

        if let Err(e) = pubsub.subscribe(&channel) {
            error!("Failed to subscribe to channel: {}", e);
            return;
        }

        loop {
            // get_message() blocks until a message arrives (no timeout variant available)
            match pubsub.get_message() {
                Ok(msg) => {
                    if let Ok(payload) = msg.get_payload::<String>()
                        && tx.send(payload).is_err()
                    {
                        // Channel closed, stop polling
                        break;
                    }
                }
                Err(e) => {
                    if e.is_timeout() {
                        // Timeout is expected, continue polling
                        continue;
                    }
                    // Other errors indicate connection issues
                    error!("Redis pub/sub error in blocking task: {}", e);
                    break;
                }
            }
        }
    });

    // Ping interval for keepalive
    let mut ping_interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Main event loop - now fully async!
    loop {
        tokio::select! {
            // Handle Redis pub/sub messages from channel
            Some(payload) = rx.recv() => {
                if sender.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }

            // Send periodic pings for keepalive
            _ = ping_interval.tick() => {
                if sender.send(Message::Ping(vec![].into())).await.is_err() {
                    break;
                }
            }

            // Handle incoming client messages
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Pong(_))) => {
                        // Client responded to ping
                    }
                    Some(Ok(Message::Close(_))) => {
                        info!("Client initiated close for job {}", job_id);
                        break;
                    }
                    Some(Err(e)) => {
                        error!("WebSocket error: {}", e);
                        break;
                    }
                    None => {
                        // Connection closed
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    // Clean up: dropping tx will cause redis_handle to exit
    drop(rx);
    let _ = redis_handle.await;

    info!("WebSocket disconnected for job {}", job_id);
}

// Old insecure download endpoint removed - replaced with secure token-based download (Phase 6)
// See download_results() below for the new implementation with password verification

/// Upload chunk endpoint (for chunked uploads >50MB)
pub async fn upload_chunk(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<StatusCode, AppError> {
    info!("Chunk upload request received");

    // Initialize file validator
    let validator = FileValidator::new();

    let mut upload_id: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut file_type: Option<String> = None;
    let mut chunk_index: Option<usize> = None;
    let mut total_chunks: Option<usize> = None;
    let mut chunk_data: Option<Vec<u8>> = None;

    // Process multipart form fields
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("Failed to read multipart field: {}", e)))?
    {
        let name = field.name().unwrap_or("").to_string();

        match name.as_str() {
            "upload_id" => {
                upload_id = Some(field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read upload_id: {}", e))
                })?);
            }
            "filename" => {
                filename = Some(field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read filename: {}", e))
                })?);
            }
            "file_type" => {
                file_type = Some(field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read file_type: {}", e))
                })?);
            }
            "chunk_index" => {
                let text = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read chunk_index: {}", e))
                })?;
                chunk_index =
                    Some(text.parse().map_err(|e| {
                        AppError::BadRequest(format!("Invalid chunk_index: {}", e))
                    })?);
            }
            "total_chunks" => {
                let text = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read total_chunks: {}", e))
                })?;
                total_chunks =
                    Some(text.parse().map_err(|e| {
                        AppError::BadRequest(format!("Invalid total_chunks: {}", e))
                    })?);
            }
            "chunk" => {
                chunk_data = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|e| {
                            AppError::BadRequest(format!("Failed to read chunk data: {}", e))
                        })?
                        .to_vec(),
                );
            }
            _ => {
                warn!("Unknown chunk upload field: {}", name);
            }
        }
    }

    // Validate required fields
    let upload_id =
        upload_id.ok_or_else(|| AppError::BadRequest("Missing upload_id".to_string()))?;
    let filename = filename.ok_or_else(|| AppError::BadRequest("Missing filename".to_string()))?;
    let file_type =
        file_type.ok_or_else(|| AppError::BadRequest("Missing file_type".to_string()))?;
    let chunk_index =
        chunk_index.ok_or_else(|| AppError::BadRequest("Missing chunk_index".to_string()))?;
    let total_chunks =
        total_chunks.ok_or_else(|| AppError::BadRequest("Missing total_chunks".to_string()))?;
    let chunk_data =
        chunk_data.ok_or_else(|| AppError::BadRequest("Missing chunk data".to_string()))?;

    // SECURITY: upload_id becomes a path component below - reject anything
    // that isn't a plain alnum/underscore/hyphen token before it touches disk.
    validator
        .validate_upload_id(&upload_id)
        .map_err(|e| AppError::BadRequest(format!("Invalid upload_id: {}", e)))?;

    // SECURITY: Validate chunk before writing to disk. The sanitized name
    // (not the raw `filename`) is what actually gets written to disk below.
    let chunk_bytes = axum::body::Bytes::from(chunk_data.clone());
    let safe_filename = validator
        .validate_chunk(&filename, &chunk_bytes, chunk_index, total_chunks)
        .map_err(|e| AppError::BadRequest(format!("Invalid chunk: {}", e)))?;

    info!(
        "Chunk validated: {} ({}/{}, {} bytes)",
        filename,
        chunk_index + 1,
        total_chunks,
        chunk_data.len()
    );

    // Create upload session directory
    let upload_session_dir = state.upload_dir().join("chunks").join(&upload_id);
    tokio::fs::create_dir_all(&upload_session_dir)
        .await
        .map_err(|e| {
            AppError::Internal(format!("Failed to create upload session directory: {}", e))
        })?;

    // Save chunk to disk
    let chunk_filename = format!("{}_{:04}", safe_filename, chunk_index);
    let chunk_path = upload_session_dir.join(&chunk_filename);

    let mut file = tokio::fs::File::create(&chunk_path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create chunk file: {}", e)))?;
    file.write_all(&chunk_data)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to write chunk: {}", e)))?;

    info!(
        "Saved chunk {}/{} for file {} (upload_id: {})",
        chunk_index + 1,
        total_chunks,
        filename,
        upload_id
    );

    // Store chunk metadata in Redis for tracking
    let metadata_key = format!("chunk:{}:{}:{}", upload_id, filename, chunk_index);
    let metadata = serde_json::json!({
        "filename": filename,
        "file_type": file_type,
        "chunk_index": chunk_index,
        "total_chunks": total_chunks,
        "size": chunk_data.len(),
    })
    .to_string();

    let mut conn = state
        .redis_client()
        .get_connection()
        .map_err(|e| AppError::Internal(format!("Failed to get Redis connection: {}", e)))?;

    conn.set_ex::<_, _, ()>(&metadata_key, metadata, 3600) // 1 hour expiry
        .map_err(|e| AppError::Internal(format!("Failed to store chunk metadata: {}", e)))?;

    Ok(StatusCode::OK)
}

/// Finalize chunked upload endpoint
pub async fn finalize_upload(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<JobSubmitResponse>, AppError> {
    info!("Finalizing chunked upload");
    let mut upload_id: Option<String> = None;
    let mut output_formats = Vec::new();
    let mut quality_threshold = QualityThreshold::default(); // Default R² ≥ 0.9
    let mut user_email: Option<String> = None; // REQUIRED: Email for job ownership and notifications
    let mut vcf_format = "merged".to_string(); // Default to merged VCF

    // Process multipart form fields
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("Failed to read multipart field: {}", e)))?
    {
        let name = field.name().unwrap_or("").to_string();

        match name.as_str() {
            "upload_id" => {
                upload_id = Some(field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read upload_id: {}", e))
                })?);
            }
            "output_formats" => {
                let data = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read output formats: {}", e))
                })?;

                // Parse format value (can be single format or comma-separated)
                let formats: Vec<OutputFormat> = data
                    .split(',')
                    .filter_map(|s| match s.trim().to_lowercase().as_str() {
                        "parquet" => Some(OutputFormat::Parquet),
                        "sqlite" => Some(OutputFormat::Sqlite),
                        "vcf" => Some(OutputFormat::Vcf),
                        _ => None,
                    })
                    .collect();

                // Accumulate formats (multiple fields with same name)
                output_formats.extend(formats);
            }
            "quality_threshold" => {
                let data = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read quality threshold: {}", e))
                })?;

                // Parse quality threshold value
                quality_threshold = match data.trim().to_lowercase().as_str() {
                    "none" => QualityThreshold::None,
                    "r080" | "0.8" => QualityThreshold::R080,
                    "r090" | "0.9" => QualityThreshold::R090,
                    _ => {
                        warn!("Unknown quality threshold '{}', using default (r090)", data);
                        QualityThreshold::R090
                    }
                };
            }
            "user_email" => {
                let email = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read user email: {}", e))
                })?;

                // Basic email validation
                if !email.trim().is_empty() && email.contains('@') {
                    user_email = Some(email.trim().to_string());
                    info!(
                        "Chunked upload will send download notification to {}",
                        email.trim()
                    );
                } else {
                    warn!("Invalid email provided: {}", email);
                }
            }
            "vcf_format" => {
                let format = field.text().await.map_err(|e| {
                    AppError::BadRequest(format!("Failed to read VCF format: {}", e))
                })?;

                // Validate and store VCF format preference
                vcf_format = match format.trim().to_lowercase().as_str() {
                    "merged" => "merged".to_string(),
                    "per_chromosome" => "per_chromosome".to_string(),
                    _ => {
                        warn!("Unknown VCF format '{}', using default (merged)", format);
                        "merged".to_string()
                    }
                };
                info!("Chunked upload VCF format preference: {}", vcf_format);
            }
            _ => {
                warn!("Unknown finalize field: {}", name);
            }
        }
    }

    // Deduplicate formats (in case same format sent multiple times)
    output_formats.sort();
    output_formats.dedup();

    // Default to Parquet + VCF if no formats specified
    if output_formats.is_empty() {
        output_formats.push(OutputFormat::Parquet);
        output_formats.push(OutputFormat::Vcf);
    }

    let upload_id =
        upload_id.ok_or_else(|| AppError::BadRequest("Missing upload_id".to_string()))?;

    // SECURITY: upload_id becomes a path component below - reject anything
    // that isn't a plain alnum/underscore/hyphen token before it touches disk.
    FileValidator::new()
        .validate_upload_id(&upload_id)
        .map_err(|e| AppError::BadRequest(format!("Invalid upload_id: {}", e)))?;

    // PUBLIC PLATFORM: Require email for job ownership and notifications
    let user_email = user_email.ok_or_else(|| {
        AppError::BadRequest("Email address is required for job submission".to_string())
    })?;

    info!("Finalizing chunked upload: {}", upload_id);
    info!("Job output formats: {:?}", output_formats);
    info!("Job quality threshold: {:?}", quality_threshold);

    // Generate job ID
    let job_id = Uuid::new_v4();

    // Create job-specific upload directory
    let job_upload_dir = state.upload_dir().join(job_id.to_string());
    tokio::fs::create_dir_all(&job_upload_dir)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create upload directory: {}", e)))?;

    // Phase 7.1: Skip reassembly - let worker handle it to avoid HTTP timeout
    // Verify upload session exists
    let upload_session_dir = state.upload_dir().join("chunks").join(&upload_id);
    if !upload_session_dir.exists() {
        return Err(AppError::BadRequest("Upload session not found".to_string()));
    }

    info!("Upload session verified, deferring chunk reassembly to worker");

    // Create job in database with VCF format metadata
    let created_at = Utc::now();
    let metadata = serde_json::json!({
        "vcf_format": vcf_format
    });

    // PUBLIC PLATFORM: no login session - the requester's own email becomes
    // the row's owner, so it doubles as the RLS context for this insert.
    let mut tx = db::scoped_tx_for_user(state.db_pool(), &user_email).await?;
    sqlx::query(
        "INSERT INTO genetics_jobs (id, user_id, status, created_at, metadata) VALUES ($1, $2, $3, $4, $5)"
    )
    .bind(job_id)
    .bind(&user_email)
    .bind("pending")
    .bind(created_at)
    .bind(&metadata)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Failed to create job in database: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit job creation: {}", e)))?;

    // Generate recovery codes (CPU-intensive: 8 Argon2id hashes)
    let (plaintext_codes, hashed_codes) = tokio::task::spawn_blocking(generate_recovery_codes)
        .await
        .map_err(|e| AppError::Internal(format!("Recovery code generation task failed: {}", e)))?
        .map_err(|e| AppError::Internal(format!("Failed to generate recovery codes: {}", e)))?;

    // Store hashed recovery codes in database
    for hash in &hashed_codes {
        sqlx::query(
            "INSERT INTO genetics.genetics_recovery_codes (job_id, code_hash) VALUES ($1, $2)",
        )
        .bind(job_id)
        .bind(hash)
        .execute(state.db_pool())
        .await
        .map_err(|e| AppError::Internal(format!("Failed to store recovery code: {}", e)))?;
    }

    info!(
        "Generated {} recovery codes for job {}",
        plaintext_codes.len(),
        job_id
    );

    // Create results directory for job
    let job_results_dir = state.results_dir().join(job_id.to_string());
    tokio::fs::create_dir_all(&job_results_dir)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to create results directory: {}", e)))?;

    // Enqueue job
    let job_queue = JobQueue::new(state.redis_client().clone());
    let payload = JobPayload {
        job_id,
        user_id: user_email.clone(), // PUBLIC PLATFORM: Email is the user identifier
        user_email: Some(user_email.clone()), // Also store in email field for notifications
        upload_dir: job_upload_dir.to_string_lossy().to_string(),
        output_dir: job_results_dir.to_string_lossy().to_string(),
        output_formats: output_formats.clone(),
        quality_threshold,
        chunked_upload: true, // Phase 7.1: Worker will reassemble chunks
        upload_session_id: Some(upload_id.clone()), // Phase 7.1: For chunk reassembly
    };

    job_queue
        .enqueue(&payload)
        .map_err(|e| AppError::Internal(format!("Failed to enqueue job: {}", e)))?;

    info!("Job {} queued successfully (from chunked upload)", job_id);

    Ok(Json(JobSubmitResponse {
        job_id,
        status: JobStatus::Queued,
        created_at,
        estimated_completion: None,
        recovery_codes: Some(plaintext_codes),
    }))
}

// ==============================================================================
// PHASE 6: SECURE DOWNLOAD ENDPOINT
// ==============================================================================

/// Download request parameters (token from query, password from body or query)
#[derive(Debug, Clone, Deserialize)]
pub struct DownloadRequest {
    token: String,
    password: Option<String>,
}

/// Database record for job download
#[derive(Debug, sqlx::FromRow)]
struct JobDownloadRecord {
    id: Uuid,
    status: String,
    result_path: Option<String>,
    metadata: Option<serde_json::Value>,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    download_password_hash: Option<String>,
    download_attempts: i32,
    max_download_attempts: i32,
    last_download_attempt: Option<chrono::DateTime<chrono::Utc>>,
}

/// Validated job returned after credential verification
struct ValidatedJob {
    id: Uuid,
    owner: String,
    result_path: Option<String>,
    metadata: Option<serde_json::Value>,
}

/// Count a credential guess, refusing it once the job's cap is reached. Fails
/// closed: without Redis the guess cannot be counted, so it is not checked.
fn limit_attempts(redis: &redis::Client, scope: Scope, job_id: Uuid) -> Result<(), AppError> {
    let allowed = attempts::register(redis, scope, job_id)
        .map_err(|e| AppError::Internal(format!("Failed to count attempt: {}", e)))?;
    if allowed {
        Ok(())
    } else {
        warn!("Too many {:?} attempts for job {}", scope, job_id);
        Err(AppError::TooManyRequests)
    }
}

/// Reset a job's guess count. A failure only leaves the old count to expire.
fn forget_attempts(redis: &redis::Client, scope: Scope, job_id: Uuid) {
    if let Err(e) = attempts::clear(redis, scope, job_id) {
        warn!(
            "Failed to reset {:?} attempts for job {}: {}",
            scope, job_id, e
        );
    }
}

/// What the emailed token and password are being used for
#[derive(Debug, Clone, Copy, PartialEq)]
enum Access {
    /// Fetching the result archive
    Download,
    /// Reading the dashboard data
    Insights,
}

/// Validate download credentials (token + password) against the database.
///
/// Validates status, expiry, guess limit and password. Downloads are also
/// refused past the job's download limit and shortly after the previous one;
/// neither applies to the dashboard, which the download page links to.
/// Does NOT increment download_attempts (caller decides whether to count the access).
async fn validate_download_credentials(
    token: &str,
    password: &str,
    access: Access,
    pool: &sqlx::PgPool,
    redis: &redis::Client,
) -> Result<ValidatedJob, AppError> {
    let client_ip = "unknown".to_string();

    // The token IS the capability here (there's no job_id in this request),
    // so it has to be resolved to an owner before the real, RLS-restricted
    // row can be read - same problem as scoped_tx_for_job, different key.
    let (mut tx, _job_id, owner) = db::scoped_tx_for_token(pool, token).await?;

    let job: Option<JobDownloadRecord> = sqlx::query_as(
        r#"
        SELECT id, user_id, status, result_path, metadata, expires_at,
               download_password_hash, download_attempts,
               max_download_attempts, last_download_attempt
        FROM genetics_jobs
        WHERE download_token = $1
        "#,
    )
    .bind(token)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let job = job.ok_or(AppError::NotFound)?;
    let job_id = job.id;

    if job.status != "completed" {
        let _ = record_download_attempt(
            pool,
            job_id,
            &client_ip,
            "unknown",
            true,
            false,
            true,
            false,
            "job_not_found",
        )
        .await;
        return Err(AppError::BadRequest("Job not completed".to_string()));
    }

    if let Some(expires_at) = job.expires_at
        && expires_at < Utc::now()
    {
        let _ = record_download_attempt(
            pool,
            job_id,
            &client_ip,
            "unknown",
            true,
            true,
            true,
            false,
            "job_expired",
        )
        .await;
        return Err(AppError::BadRequest("Download link expired".to_string()));
    }

    if access == Access::Download && job.download_attempts >= job.max_download_attempts {
        let _ = record_download_attempt(
            pool,
            job_id,
            &client_ip,
            "unknown",
            true,
            true,
            true,
            false,
            "max_attempts_exceeded",
        )
        .await;
        return Err(AppError::BadRequest(
            "Maximum download attempts exceeded".to_string(),
        ));
    }

    if access == Access::Download
        && let Some(last_attempt) = job.last_download_attempt
    {
        let since_last = Utc::now().signed_duration_since(last_attempt);
        if since_last.num_seconds() < 20 {
            let _ = record_download_attempt(
                pool,
                job_id,
                &client_ip,
                "unknown",
                true,
                true,
                true,
                false,
                "rate_limited",
            )
            .await;
            return Err(AppError::BadRequest(
                "Too many attempts, please wait".to_string(),
            ));
        }
    }

    let password_hash = job
        .download_password_hash
        .as_ref()
        .ok_or_else(|| AppError::Internal("No password hash found".to_string()))?;

    if let Err(e) = limit_attempts(redis, Scope::Download, job_id) {
        let _ = record_download_attempt(
            pool,
            job_id,
            &client_ip,
            "unknown",
            true,
            true,
            true,
            false,
            "rate_limited",
        )
        .await;
        return Err(e);
    }

    let password_valid = verify_password(password, password_hash)
        .map_err(|e| AppError::Internal(format!("Password verification failed: {}", e)))?;

    if !password_valid {
        let _ = record_download_attempt(
            pool,
            job_id,
            &client_ip,
            "unknown",
            true,
            true,
            true,
            false,
            "invalid_password",
        )
        .await;
        return Err(AppError::BadRequest("Invalid password".to_string()));
    }

    forget_attempts(redis, Scope::Download, job_id);

    Ok(ValidatedJob {
        id: job_id,
        owner,
        result_path: job.result_path,
        metadata: job.metadata,
    })
}

/// Download a completed job's results with token and password
///
/// PUBLIC PLATFORM: Token+password based download (no authentication required)
/// Security is enforced through cryptographically secure tokens and Argon2id password hashing
#[axum::debug_handler]
pub async fn download_results(
    Query(query_params): Query<DownloadRequest>,
    State(state): State<AppState>,
) -> Result<Response, AppError> {
    let token = query_params.token;
    let password = query_params
        .password
        .ok_or_else(|| AppError::BadRequest("Password required".to_string()))?;

    info!(
        "Download attempt with token: {}...",
        &token[..8.min(token.len())]
    );

    let validated = validate_download_credentials(
        &token,
        &password,
        Access::Download,
        state.db_pool(),
        state.redis_client(),
    )
    .await?;
    let job_id = validated.id;

    // Increment download attempts (downloads are destructive -- count them)
    let mut tx = db::scoped_tx_for_user(state.db_pool(), &validated.owner).await?;
    sqlx::query(
        "UPDATE genetics.genetics_jobs
         SET download_attempts = download_attempts + 1,
             last_download_attempt = NOW()
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Failed to update attempts: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let client_ip = "unknown".to_string();
    let _ = record_download_attempt(
        state.db_pool(),
        job_id,
        &client_ip,
        "unknown",
        true,
        true,
        true,
        true,
        "success",
    )
    .await;

    // Get result file path
    let result_path = validated
        .result_path
        .ok_or_else(|| AppError::Internal("No result path found".to_string()))?;

    let file_path = PathBuf::from(&result_path);
    if !file_path.exists() {
        error!("Result file not found: {:?}", file_path);
        return Err(AppError::Internal("Result file not found".to_string()));
    }

    // Get file metadata for Content-Length
    let file_metadata = tokio::fs::metadata(&file_path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to get file metadata: {}", e)))?;

    let file_size = file_metadata.len();

    // Read file for download
    let file = tokio::fs::File::open(&file_path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to open file: {}", e)))?;

    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("results.zip");

    let stream = ReaderStream::new(file);
    let body = axum::body::Body::from_stream(stream);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/zip".parse().unwrap());
    headers.insert(
        header::CONTENT_LENGTH,
        file_size.to_string().parse().unwrap(),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{}\"", file_name)
            .parse()
            .unwrap(),
    );

    info!(
        "Serving download for job {}: {} ({} bytes)",
        job_id, file_name, file_size
    );

    Ok((headers, body).into_response())
}

/// Record download attempt in audit table
// Each argument maps to one audit column.
#[allow(clippy::too_many_arguments)]
async fn record_download_attempt(
    pool: &sqlx::PgPool,
    job_id: Uuid,
    ip_address: &str,
    user_agent: &str,
    token_provided: bool,
    token_valid: bool,
    password_provided: bool,
    password_valid: bool,
    attempt_result: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO genetics.genetics_download_attempts
            (job_id, ip_address, user_agent, token_provided, token_valid,
             password_provided, password_valid, attempt_result)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        "#,
    )
    .bind(job_id)
    .bind(ip_address)
    .bind(user_agent)
    .bind(token_provided)
    .bind(token_valid)
    .bind(password_provided)
    .bind(password_valid)
    .bind(attempt_result)
    .execute(pool)
    .await?;

    Ok(())
}

// ==============================================================================
// VISUALIZATION ENDPOINT
// ==============================================================================

/// Get visualization data for a completed job using the same token+password as download.
///
/// Visualization views do NOT count against the download attempt limit (non-destructive).
pub async fn get_visualization(
    Query(query_params): Query<DownloadRequest>,
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token = query_params.token;
    let password = query_params
        .password
        .ok_or_else(|| AppError::BadRequest("Password required".to_string()))?;

    let validated = validate_download_credentials(
        &token,
        &password,
        Access::Insights,
        state.db_pool(),
        state.redis_client(),
    )
    .await?;

    let viz_data = validated
        .metadata
        .and_then(|m| m.get("visualization").cloned())
        .ok_or(AppError::NotFound)?;

    info!("Serving visualization data for job {}", validated.id);

    Ok(Json(viz_data))
}

/// Get visualization data using job_id + password (direct access without email token).
///
/// This allows users to access their visualization from the job lookup page
/// or home page without needing the email download link.
pub async fn get_visualization_by_job(
    Path(job_id): Path<Uuid>,
    Query(params): Query<HashMap<String, String>>,
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    let password = params
        .get("password")
        .ok_or_else(|| AppError::BadRequest("Password required".to_string()))?;

    let (mut tx, _owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;

    let row: Option<(String, Option<String>, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT status, download_password_hash, metadata
         FROM genetics.genetics_jobs WHERE id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Database error: {}", e)))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let (status, password_hash, metadata) = row.ok_or(AppError::NotFound)?;

    if status != "completed" {
        return Err(AppError::BadRequest("Job not completed".to_string()));
    }

    let hash =
        password_hash.ok_or_else(|| AppError::Internal("No password hash found".to_string()))?;

    limit_attempts(state.redis_client(), Scope::JobPassword, job_id)?;

    let valid = verify_password(password, &hash)
        .map_err(|e| AppError::Internal(format!("Password verification failed: {}", e)))?;

    if !valid {
        return Err(AppError::BadRequest("Invalid password".to_string()));
    }
    forget_attempts(state.redis_client(), Scope::JobPassword, job_id);

    let viz_data = metadata
        .and_then(|m| m.get("visualization").cloned())
        .ok_or(AppError::NotFound)?;

    info!(
        "Serving visualization data for job {} (direct access)",
        job_id
    );

    Ok(Json(viz_data))
}

// ==============================================================================
// JOB MANAGEMENT ENDPOINTS
// ==============================================================================

/// (id, status, created_at, started_at, completed_at, expires_at, download_token)
type PublicStatusRow = (
    Uuid,
    String,
    chrono::DateTime<Utc>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
    Option<String>,
);

/// (id, status, user_email, download_token, completed_at, expires_at, last_email_resent_at)
type ResendEmailRow = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
);

/// Public job status lookup (no auth required, UUID is the secret)
pub async fn get_job_public_status(
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
) -> Result<Json<JobPublicStatusResponse>, AppError> {
    let (mut tx, _owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;

    let row: Option<PublicStatusRow> = sqlx::query_as(
        "SELECT id, status, created_at, started_at, completed_at, expires_at, download_token
             FROM genetics.genetics_jobs WHERE id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Database query failed: {}", e)))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let (id, status, created_at, started_at, completed_at, expires_at, download_token) =
        row.ok_or(AppError::NotFound)?;

    let has_download = download_token.is_some()
        && status == "completed"
        && expires_at.is_some_and(|exp| exp > Utc::now());

    Ok(Json(JobPublicStatusResponse {
        job_id: id,
        status,
        created_at,
        started_at,
        completed_at,
        expires_at,
        has_download,
    }))
}

/// Resend download email (rate-limited: 1 per 5 minutes)
pub async fn resend_email(
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
) -> Result<Json<ResendEmailResponse>, AppError> {
    // Fetch job details
    let (mut tx, owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;

    let row: Option<ResendEmailRow> =
        sqlx::query_as(
            "SELECT id, status, user_email, download_token, completed_at, expires_at, last_email_resent_at
             FROM genetics.genetics_jobs WHERE id = $1"
        )
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Internal(format!("Database query failed: {}", e)))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let (_id, status, user_email, download_token, completed_at, expires_at, last_resent) =
        row.ok_or(AppError::NotFound)?;

    // Validate job state
    if status != "completed" {
        return Err(AppError::BadRequest("Job is not completed yet".to_string()));
    }
    if let Some(exp) = expires_at
        && exp < Utc::now()
    {
        return Err(AppError::BadRequest("Job has expired".to_string()));
    }
    let user_email = user_email
        .ok_or_else(|| AppError::BadRequest("No email address on file for this job".to_string()))?;
    let download_token = download_token
        .ok_or_else(|| AppError::Internal("Job completed but has no download token".to_string()))?;

    // Rate limit: 5 minutes between resends
    if let Some(last) = last_resent {
        let since = Utc::now().signed_duration_since(last);
        if since.num_seconds() < 300 {
            let next_available = last + chrono::Duration::seconds(300);
            return Ok(Json(ResendEmailResponse {
                success: false,
                message: "Please wait before requesting another email resend".to_string(),
                next_resend_available_at: Some(next_available),
            }));
        }
    }

    // Generate NEW password (invalidates the old one)
    let new_password = tokio::task::spawn_blocking(generate_download_password)
        .await
        .map_err(|e| AppError::Internal(format!("Password generation task failed: {}", e)))?
        .map_err(|e| AppError::Internal(format!("Failed to generate password: {}", e)))?;

    let new_password_clone = new_password.clone();
    let new_hash = tokio::task::spawn_blocking(move || hash_password(&new_password_clone))
        .await
        .map_err(|e| AppError::Internal(format!("Password hashing task failed: {}", e)))?
        .map_err(|e| AppError::Internal(format!("Failed to hash password: {}", e)))?;

    // Update credentials and reset attempts. Fresh transaction rather than
    // reusing the one above - that one is already committed, and we don't
    // want to hold a transaction open across the SMTP send that follows.
    let mut tx = db::scoped_tx_for_user(state.db_pool(), &owner).await?;
    sqlx::query(
        "UPDATE genetics.genetics_jobs
         SET download_password_hash = $1, download_attempts = 0,
             last_download_attempt = NULL, last_email_resent_at = NOW()
         WHERE id = $2",
    )
    .bind(&new_hash)
    .bind(job_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Internal(format!("Failed to update credentials: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    // A new password makes earlier guesses irrelevant
    forget_attempts(state.redis_client(), Scope::Download, job_id);
    forget_attempts(state.redis_client(), Scope::JobPassword, job_id);

    // Send email with existing token + new password
    let completed_at = completed_at.unwrap_or_else(Utc::now);
    let expires_at = expires_at.unwrap_or_else(|| Utc::now() + chrono::Duration::hours(24));

    let email_sender = crate::email::EmailSender::from_env()
        .map_err(|e| AppError::Internal(format!("Failed to initialize email sender: {}", e)))?;

    email_sender
        .send_download_notification(
            job_id,
            &user_email,
            &download_token,
            &new_password,
            &completed_at,
            &expires_at,
        )
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    info!("Resent download email for job {} to {}", job_id, user_email);

    let next_available = Utc::now() + chrono::Duration::seconds(300);
    Ok(Json(ResendEmailResponse {
        success: true,
        message:
            "A new download email has been sent. Any previously sent passwords are no longer valid."
                .to_string(),
        next_resend_available_at: Some(next_available),
    }))
}

/// Delete job data using a recovery code
pub async fn delete_job_with_recovery(
    State(state): State<AppState>,
    Path(job_id): Path<Uuid>,
    Json(body): Json<DeleteJobRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Fetch job
    let (mut tx, owner) = db::scoped_tx_for_job(state.db_pool(), job_id).await?;
    let row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT id, status FROM genetics.genetics_jobs WHERE id = $1")
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Internal(format!("Database query failed: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    let (_id, status) = row.ok_or(AppError::NotFound)?;

    if status == "user_deleted" {
        return Err(AppError::BadRequest(
            "This job has already been deleted".to_string(),
        ));
    }

    // Normalize the provided recovery code
    let normalized_code = normalize_recovery_code(&body.recovery_code);
    if normalized_code.len() != 12 {
        return Err(AppError::BadRequest(
            "Invalid recovery code format".to_string(),
        ));
    }

    // Fetch all unused recovery codes for this job
    let codes: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, code_hash FROM genetics.genetics_recovery_codes
         WHERE job_id = $1 AND used = false",
    )
    .bind(job_id)
    .fetch_all(state.db_pool())
    .await
    .map_err(|e| AppError::Internal(format!("Failed to fetch recovery codes: {}", e)))?;

    if codes.is_empty() {
        return Err(AppError::Forbidden);
    }

    limit_attempts(state.redis_client(), Scope::RecoveryCode, job_id)?;

    // Verify the code against each hash (CPU-intensive, use spawn_blocking)
    let codes_clone = codes.clone();
    let code_for_verify = normalized_code.clone();
    let matched_code_id = tokio::task::spawn_blocking(move || {
        for (code_id, hash) in &codes_clone {
            if let Ok(true) = verify_password(&code_for_verify, hash) {
                return Some(*code_id);
            }
        }
        None
    })
    .await
    .map_err(|e| AppError::Internal(format!("Recovery code verification task failed: {}", e)))?;

    let matched_id = matched_code_id.ok_or(AppError::Forbidden)?;

    // Mark the recovery code as used
    sqlx::query(
        "UPDATE genetics.genetics_recovery_codes SET used = true, used_at = NOW() WHERE id = $1",
    )
    .bind(matched_id)
    .execute(state.db_pool())
    .await
    .map_err(|e| AppError::Internal(format!("Failed to mark recovery code as used: {}", e)))?;

    // Mark the job as user_deleted
    let mut tx = db::scoped_tx_for_user(state.db_pool(), &owner).await?;
    sqlx::query("UPDATE genetics.genetics_jobs SET status = 'user_deleted' WHERE id = $1")
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to delete job: {}", e)))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to commit: {}", e)))?;

    info!("Job {} marked as user_deleted via recovery code", job_id);

    Ok(Json(serde_json::json!({
        "success": true,
        "message": "Your data has been scheduled for deletion and will be permanently removed shortly."
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_jobs_report_as_complete() {
        // The worker writes these status strings
        for (stored, expected) in [
            ("pending", JobStatus::Queued),
            ("processing", JobStatus::Processing),
            ("completed", JobStatus::Complete),
            ("failed", JobStatus::Failed),
        ] {
            assert_eq!(job_status_from_db(stored), expected, "{stored}");
        }
    }

    #[test]
    fn output_formats_come_from_result_file_names() {
        let files = [
            "GenomicData_1_51samples.vcf.gz",
            "GenomicData_1_51samples_chr1.parquet",
            "GenomicData_1_51samples.db",
            "pgs_scores.csv",
        ];
        assert_eq!(output_format_names(files), ["parquet", "sqlite", "vcf"]);
        assert!(output_format_names(["pgs_scores.csv"]).is_empty());
    }
}
