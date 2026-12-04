// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

#[allow(unused_imports)]
mod talon {
    #[cfg(test)]
    pub use ::test_support;

    pub use ::bootstrap;
    pub use ::config;
    pub use ::contracts;
    pub use ::control;
    pub use ::monty;
    pub use ::observability;
    pub use ::protocol;
    pub use ::security;
    pub use ::worker;

    pub mod storage {
        pub use ::storage_pubsub as pubsub;
        #[cfg(feature = "aws")]
        pub use ::storage_sqs as sqs;
    }
}

use anyhow::Result;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::Request;
use axum::http::Response;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
#[cfg(unix)]
use hyper::body::Incoming;
#[cfg(unix)]
use hyper::service::service_fn;
#[cfg(unix)]
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
#[cfg(unix)]
use hyper_util::server::conn::auto::Builder as HyperServerBuilder;
#[cfg(unix)]
use hyper_util::server::graceful::GracefulShutdown;
use serde::Deserialize;
#[cfg(unix)]
use std::convert::Infallible;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::sync::Arc;
use talon::bootstrap::build_control_plane;
use talon::config::Config;
use talon::config::ConfigExt;
use talon::control::topics;
use talon::control::ControlPlane;
use talon::storage::pubsub::configured_local_socket_path;
use talon::storage::pubsub::fully_qualified_subscription_name;
use talon::storage::pubsub::fully_qualified_topic_name;
use talon::storage::pubsub::LocalSocketMessagePublisher;
#[cfg(feature = "aws")]
use talon::storage::sqs::SqsMessagePublisher;
use talon::worker::scheduler_auth::PubSubPushAuthenticator;
use talon::worker::scheduler_auth::SchedulerRequestAuthenticator;
use talon::worker::WorkerEventHandler;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::signal;
use tokio::task::JoinHandle;
#[cfg(feature = "aws")]
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::body::BoxBody;
use tower::Service;
use tower::ServiceExt;
use tracing::Instrument;
#[cfg(unix)]
use url::Url;

#[cfg(feature = "heap-profile")]
use tikv_jemalloc_sys as _;

#[global_allocator]
static GLOBAL_ALLOCATOR: talon::monty::LimitedAllocator = talon::monty::LimitedAllocator;

#[cfg(all(test, feature = "heap-profile"))]
#[path = "../heap_allocator_tests.rs"]
mod heap_allocator_tests;

#[cfg(test)]
const HEALTHY_PULL_RUNTIME_RESET: std::time::Duration = std::time::Duration::from_millis(50);
#[cfg(not(test))]
const HEALTHY_PULL_RUNTIME_RESET: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(feature = "aws")]
const SQS_RECEIVE_ERROR_INITIAL_BACKOFF: std::time::Duration =
    std::time::Duration::from_millis(250);
#[cfg(feature = "aws")]
const SQS_RECEIVE_ERROR_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(10);
const DEFAULT_WORKER_THREAD_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_SESSION_DISPATCH_CONCURRENCY: usize = 16;

fn worker_thread_stack_size<F>(mut get: F) -> usize
where
    F: FnMut(&str) -> Option<String>,
{
    get("TALON_WORKER_THREAD_STACK_SIZE_BYTES")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value >= 1024 * 1024)
        .unwrap_or(DEFAULT_WORKER_THREAD_STACK_SIZE_BYTES)
}

fn next_pull_error_backoff(
    attempts: &mut u32,
    healthy_runtime: std::time::Duration,
) -> std::time::Duration {
    if healthy_runtime >= HEALTHY_PULL_RUNTIME_RESET {
        *attempts = 0;
    }
    *attempts += 1;
    std::time::Duration::from_secs(2u64.saturating_pow((*attempts).min(4)))
}

fn next_pull_reconnect_delay() -> std::time::Duration {
    std::time::Duration::from_secs(1)
}

#[async_trait::async_trait]
trait PullSubscriptionBackend: Send + Sync {
    async fn ensure_topic(&self) -> Result<()>;
    async fn ensure_subscription(&self) -> Result<()>;
    async fn receive(
        &self,
        handler: WorkerEventHandler,
        event_type: String,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Result<()>;
}

async fn handle_pull_message<
    FDispatch,
    FutDispatch,
    FAck,
    FutAck,
    FNack,
    FutNack,
    EDispatch,
    EAck,
    ENack,
>(
    event_type: &str,
    cancellation_token: &CancellationToken,
    receive_cancellation_token: &CancellationToken,
    dispatch: FDispatch,
    ack: FAck,
    nack: FNack,
) where
    FDispatch: FnOnce() -> FutDispatch,
    FutDispatch: std::future::Future<Output = std::result::Result<(), EDispatch>>,
    FAck: FnOnce() -> FutAck,
    FutAck: std::future::Future<Output = std::result::Result<(), EAck>>,
    FNack: FnOnce() -> FutNack,
    FutNack: std::future::Future<Output = std::result::Result<(), ENack>>,
    EDispatch: std::fmt::Display,
{
    if cancellation_token.is_cancelled() || receive_cancellation_token.is_cancelled() {
        let _ = nack().await;
        return;
    }

    match dispatch().await {
        Ok(()) => {
            let _ = ack().await;
        }
        Err(err) => {
            tracing::error!(event_type = %event_type, error = %err, "Pull dispatch failed");
            let _ = nack().await;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PullSubscriptionSpec {
    topic_name: &'static str,
    subscription_name: &'static str,
    event_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedPullSubscriptionSpec {
    topic_name: String,
    subscription_name: String,
    event_type: String,
}

// 2. Push Webhook Handler for Cloud Run
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcpPushMessage {
    data: String,
    message_id: String,
}

#[derive(Deserialize)]
struct GcpPushPayload {
    message: GcpPushMessage,
    subscription: String,
}

fn worker_port<F>(mut get: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    get("PORT").unwrap_or_else(|| "8081".to_string())
}

fn pull_mode_enabled<F>(mut get: F) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    get("PULL_MODE").is_some()
}

fn session_dispatch_concurrency<F>(mut get: F) -> usize
where
    F: FnMut(&str) -> Option<String>,
{
    get("TALON_WORKER_SESSION_CONCURRENCY")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_SESSION_DISPATCH_CONCURRENCY)
}

fn pubsub_project_id<F>(mut get: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    get("GCP_PROJECT_ID").unwrap_or_else(|| "talon-local".to_string())
}

fn fully_qualified_topic(project_id: &str, topic_name: &str) -> String {
    fully_qualified_topic_name(project_id, topic_name)
}

fn fully_qualified_subscription(project_id: &str, subscription_name: &str) -> String {
    fully_qualified_subscription_name(project_id, subscription_name)
}

fn worker_bind_addr(port: &str) -> String {
    format!("0.0.0.0:{}", port)
}

fn pull_subscription_specs() -> [PullSubscriptionSpec; 4] {
    [
        PullSubscriptionSpec {
            topic_name: topics::SESSION_DISPATCH_TOPIC,
            subscription_name: "talon-session-dispatch-sub",
            event_type: "session_dispatch",
        },
        PullSubscriptionSpec {
            topic_name: topics::RESOURCE_LIFECYCLE_TOPIC,
            subscription_name: "talon-resource-lifecycle-sub",
            event_type: "resource_lifecycle",
        },
        PullSubscriptionSpec {
            topic_name: topics::WORKFLOW_DISPATCH_TOPIC,
            subscription_name: "talon-workflow-dispatch-sub",
            event_type: "workflow_dispatch",
        },
        PullSubscriptionSpec {
            topic_name: topics::INDEX_EVENTS_TOPIC,
            subscription_name: "talon-index-events-sub",
            event_type: "index",
        },
    ]
}

fn resolved_pull_subscription_specs(project_id: &str) -> Vec<ResolvedPullSubscriptionSpec> {
    pull_subscription_specs()
        .into_iter()
        .map(|spec| ResolvedPullSubscriptionSpec {
            topic_name: fully_qualified_topic(project_id, spec.topic_name),
            subscription_name: fully_qualified_subscription(project_id, spec.subscription_name),
            event_type: spec.event_type.to_string(),
        })
        .collect()
}

fn local_socket_subscription_specs() -> Vec<ResolvedPullSubscriptionSpec> {
    pull_subscription_specs()
        .into_iter()
        .map(|spec| ResolvedPullSubscriptionSpec {
            topic_name: spec.topic_name.to_string(),
            subscription_name: spec.subscription_name.to_string(),
            event_type: spec.event_type.to_string(),
        })
        .collect()
}

fn sqs_subscription_specs() -> Vec<ResolvedPullSubscriptionSpec> {
    vec![ResolvedPullSubscriptionSpec {
        topic_name: "talon-sqs-worker-queue".to_string(),
        subscription_name: "talon-sqs-worker".to_string(),
        event_type: "sqs_worker_queue".to_string(),
    }]
}

fn message_broker_driver(config: &Config) -> Option<&str> {
    config
        .control_plane
        .as_ref()
        .and_then(|cp| cp.message_broker.as_ref())
        .map(|mb| mb.driver.as_str())
}

fn build_worker_handler(
    cp: Arc<ControlPlane>,
    config: Arc<Config>,
    scheduler_authenticator: Arc<SchedulerRequestAuthenticator>,
    worker_id: String,
    fanout_hub: Arc<talon::worker::fanout::FanoutHub>,
) -> WorkerEventHandler {
    WorkerEventHandler {
        cp,
        config,
        mcp_registry: Arc::new(talon::worker::mcp_registry::McpRegistry::new()),
        scheduler_authenticator,
        worker_id,
        fanout_hub,
        session_cancellations: Arc::new(
            talon::worker::session_control::SessionCancellationRegistry::default(),
        ),
    }
}

#[derive(Clone)]
struct PushWebhookState {
    handler: WorkerEventHandler,
    authenticator: Arc<PubSubPushAuthenticator>,
}

struct AuthorizedPubSubPush;

#[async_trait::async_trait]
impl axum::extract::FromRequestParts<PushWebhookState> for AuthorizedPubSubPush {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &PushWebhookState,
    ) -> std::result::Result<Self, Self::Rejection> {
        if let Err(err) = state.authenticator.authorize(&parts.headers).await {
            tracing::warn!(error = %err, "Rejected Pub/Sub push webhook request");
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(Self)
    }
}

fn authorize_worker_grpc_request(
    request: tonic::Request<()>,
) -> std::result::Result<tonic::Request<()>, tonic::Status> {
    let auth_header = request
        .metadata()
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    talon::security::platform_jwt::authorize_worker_grpc_authorization_header(auth_header)
        .map_err(|err| {
            tracing::warn!(error = %err, "Rejected unauthorized worker gRPC request");
            tonic::Status::unauthenticated("unauthorized worker gRPC request")
        })?;
    Ok(request)
}

#[cfg(test)]
fn worker_router(handler: WorkerEventHandler) -> Router {
    worker_router_with_push_auth(handler, Arc::new(PubSubPushAuthenticator::deny_all()))
}

fn worker_router_with_push_auth(
    handler: WorkerEventHandler,
    pubsub_push_authenticator: Arc<PubSubPushAuthenticator>,
) -> Router {
    use tonic::transport::Server;

    let fanout_service =
        talon::protocol::worker_proto::fanout_service_server::FanoutServiceServer::with_interceptor(
            talon::worker::fanout::FanoutServiceImpl::new(handler.fanout_hub.clone()),
            authorize_worker_grpc_request,
        );
    let control_service =
        talon::protocol::worker_proto::session_control_service_server::SessionControlServiceServer::with_interceptor(
            talon::worker::session_control::SessionControlServiceImpl::new(
                handler.session_cancellations.clone(),
            ),
            authorize_worker_grpc_request,
        );
    let tonic_service = Server::builder()
        .accept_http1(true)
        .add_service(fanout_service)
        .add_service(control_service)
        .into_service::<BoxBody>();

    let push_router = Router::new()
        .route("/pubsub/push", post(push_webhook))
        .with_state(PushWebhookState {
            handler: handler.clone(),
            authenticator: pubsub_push_authenticator,
        });

    Router::new()
        .route("/schedules/fire", post(schedule_fire))
        .nest(
            "/mcp/talon-ops",
            talon::worker::talon_ops::talon_ops_router(handler.clone()),
        )
        .with_state(handler)
        .merge(push_router)
        .fallback_service(grpc_service(tonic_service))
}

fn grpc_service<S>(service: S) -> axum::routing::RouterIntoService<Body, ()>
where
    S: Service<Request<BoxBody>, Response = Response<BoxBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: std::fmt::Display + Send + Sync + 'static,
{
    Router::new()
        .fallback_service(tower::service_fn(move |request: Request<Body>| {
            let mut service = service.clone();
            async move {
                let request = request.map(tonic::body::boxed);
                let response = match service.ready().await {
                    Ok(ready_service) => ready_service.call(request).await,
                    Err(err) => {
                        tracing::error!(%err, "worker gRPC service was not ready");
                        return Ok::<_, std::convert::Infallible>(internal_server_error());
                    }
                };
                match response {
                    Ok(response) => Ok(response.into_response()),
                    Err(err) => {
                        tracing::error!(%err, "worker gRPC service failed");
                        Ok(internal_server_error())
                    }
                }
            }
        }))
        .into_service()
}

fn internal_server_error() -> axum::response::Response {
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

struct GcpPullSubscriptionBackend {
    client: google_cloud_pubsub::client::Client,
    topic_name: String,
    subscription_name: String,
}

struct LocalSocketPullSubscriptionBackend {
    subscriber: talon::storage::pubsub::LocalSocketSubscriber,
    topic_name: String,
    subscription_name: String,
}

#[cfg(feature = "aws")]
struct SqsPullSubscriptionBackend {
    publisher: SqsMessagePublisher,
}

impl GcpPullSubscriptionBackend {
    async fn new(
        project_id: String,
        topic_name: String,
        subscription_name: String,
    ) -> Result<Self> {
        use google_cloud_pubsub::client::Client;
        use google_cloud_pubsub::client::ClientConfig;

        let mut pubsub_config = ClientConfig::default().with_auth().await?;
        pubsub_config.project_id = Some(project_id);
        let client = Client::new(pubsub_config).await?;
        Ok(Self {
            client,
            topic_name,
            subscription_name,
        })
    }
}

impl LocalSocketPullSubscriptionBackend {
    async fn new(
        socket_path: PathBuf,
        topic_name: String,
        subscription_name: String,
    ) -> Result<Self> {
        let publisher = LocalSocketMessagePublisher::new(socket_path).await?;
        Ok(Self {
            subscriber: publisher.subscriber(),
            topic_name,
            subscription_name,
        })
    }
}

#[cfg(feature = "aws")]
impl SqsPullSubscriptionBackend {
    async fn new(_topic_name: String, _subscription_name: String) -> Result<Self> {
        Ok(Self {
            publisher: SqsMessagePublisher::from_env().await?,
        })
    }
}

#[async_trait::async_trait]
impl PullSubscriptionBackend for GcpPullSubscriptionBackend {
    async fn ensure_topic(&self) -> Result<()> {
        let topic = self.client.topic(&self.topic_name);
        if !topic.exists(None).await? {
            if let Err(err) = topic.create(None, None).await {
                if !topic.exists(None).await? {
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }

    async fn ensure_subscription(&self) -> Result<()> {
        use google_cloud_pubsub::subscription::SubscriptionConfig;

        let subscription = self.client.subscription(&self.subscription_name);
        if !subscription.exists(None).await? {
            let sub_config = SubscriptionConfig {
                ack_deadline_seconds: 300,
                ..Default::default()
            };
            if let Err(err) = subscription
                .create(&self.topic_name, sub_config, None)
                .await
            {
                if !subscription.exists(None).await? {
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }

    async fn receive(
        &self,
        handler: WorkerEventHandler,
        event_type: String,
        cancellation_token: CancellationToken,
    ) -> Result<()> {
        use futures::StreamExt;

        let subscription = self.client.subscription(&self.subscription_name);
        // Keep ordered subscriptions serial; the previous receive API assigned
        // each ordering key to one worker. Unordered subscriptions keep its
        // default of ten concurrent message handlers.
        let concurrency = if subscription.config(None).await?.1.enable_message_ordering {
            1
        } else {
            10
        };
        let mut messages = subscription.subscribe(None).await?;
        let receive_loop_cancellation = cancellation_token.clone();
        messages
            .by_ref()
            .take_until(cancellation_token.cancelled())
            .for_each_concurrent(concurrency, move |message| {
                let h = handler.clone();
                let event_type = event_type.clone();
                let cancellation_token = receive_loop_cancellation.clone();
                async move {
                    handle_pull_message(
                        &event_type,
                        &cancellation_token,
                        &cancellation_token,
                        || h.dispatch(Some(&event_type), &message.message.data),
                        || message.ack(),
                        || message.nack(),
                    )
                    .await;
                }
            })
            .await;
        // Finish in-flight handlers before returning queued messages for retry.
        messages.dispose().await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl PullSubscriptionBackend for LocalSocketPullSubscriptionBackend {
    async fn ensure_topic(&self) -> Result<()> {
        Ok(())
    }

    async fn ensure_subscription(&self) -> Result<()> {
        Ok(())
    }

    async fn receive(
        &self,
        handler: WorkerEventHandler,
        event_type: String,
        cancellation_token: CancellationToken,
    ) -> Result<()> {
        use futures::StreamExt;

        let stream = self
            .subscriber
            .subscribe_named(&self.topic_name, &self.subscription_name)
            .await?;
        let concurrency = if event_type == "session_dispatch" {
            session_dispatch_concurrency(|name| std::env::var(name).ok())
        } else {
            1
        };
        tracing::info!(
            event_type = %event_type,
            concurrency,
            "Starting local socket dispatch"
        );
        let dispatch_event_type = event_type.clone();
        stream
            .take_until(cancellation_token.cancelled())
            .for_each_concurrent(concurrency, move |payload| {
                let handler = handler.clone();
                let event_type = dispatch_event_type.clone();
                let span = tracing::info_span!(
                    "LocalSocketPullSubscriptionBackend.dispatch",
                    event_type = %event_type,
                    "broker.driver" = "local_socket",
                    "worker.session_concurrency" = concurrency,
                    payload_bytes = payload.len(),
                );
                async move {
                    if let Err(err) = handler.dispatch(Some(&event_type), &payload).await {
                        tracing::error!(event_type = %event_type, error = %err, "Local socket dispatch failed");
                    }
                }
                .instrument(span)
            })
            .await;
        Ok(())
    }
}

#[cfg(feature = "aws")]
#[async_trait::async_trait]
impl PullSubscriptionBackend for SqsPullSubscriptionBackend {
    async fn ensure_topic(&self) -> Result<()> {
        self.publisher.queue_url().await?;
        Ok(())
    }

    async fn ensure_subscription(&self) -> Result<()> {
        Ok(())
    }

    async fn receive(
        &self,
        handler: WorkerEventHandler,
        _event_type: String,
        cancellation_token: CancellationToken,
    ) -> Result<()> {
        use base64::engine::general_purpose;
        use base64::Engine as _;

        let client = self.publisher.client();
        let queue_url = self.publisher.queue_url().await?;
        let wait_time_seconds = self.publisher.wait_time_seconds();
        let visibility_timeout_seconds = self.publisher.visibility_timeout_seconds();
        let concurrency = session_dispatch_concurrency(|name| std::env::var(name).ok());
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let mut in_flight = JoinSet::new();
        let mut receive_error_backoff = SQS_RECEIVE_ERROR_INITIAL_BACKOFF;

        tracing::info!(concurrency, "Starting SQS pull dispatch");
        loop {
            tokio::select! {
                Some(result) = in_flight.join_next(), if !in_flight.is_empty() => {
                    if let Err(err) = result {
                        tracing::warn!(error = %err, "SQS pull dispatch task failed");
                    }
                }
                _ = cancellation_token.cancelled() => break,
                permit = semaphore.clone().acquire_owned() => {
                    let permit = permit?;
                    let receive = client
                        .receive_message()
                        .queue_url(&queue_url)
                        .max_number_of_messages(1)
                        .message_attribute_names(TALON_TOPIC_ATTRIBUTE)
                        .wait_time_seconds(wait_time_seconds)
                        .visibility_timeout(visibility_timeout_seconds)
                        .send();
                    let response = tokio::select! {
                        _ = cancellation_token.cancelled() => {
                            drop(permit);
                            break;
                        }
                        response = receive => match response {
                            Ok(response) => {
                                receive_error_backoff = SQS_RECEIVE_ERROR_INITIAL_BACKOFF;
                                response
                            }
                            Err(err) => {
                                tracing::warn!(
                                    backoff_ms = receive_error_backoff.as_millis(),
                                    error = %err,
                                    "SQS receive_message failed; backing off before retry"
                                );
                                drop(permit);
                                tokio::select! {
                                    _ = cancellation_token.cancelled() => break,
                                    _ = tokio::time::sleep(receive_error_backoff) => {}
                                }
                                receive_error_backoff = (receive_error_backoff * 2).min(SQS_RECEIVE_ERROR_MAX_BACKOFF);
                                continue;
                            }
                        }
                    };
                    let Some(message) = response.messages().first().cloned() else {
                        drop(permit);
                        continue;
                    };
                    let Some(receipt_handle) = message.receipt_handle().map(str::to_string) else {
                        drop(permit);
                        continue;
                    };
                    let topic_name = match sqs_message_topic(&message) {
                        Some(topic_name) => topic_name,
                        None => {
                            tracing::warn!(
                                attribute = TALON_TOPIC_ATTRIBUTE,
                                "SQS pull message missing Talon topic attribute; deleting malformed message"
                            );
                            let _ = client
                                .delete_message()
                                .queue_url(&queue_url)
                                .receipt_handle(receipt_handle)
                                .send()
                                .await;
                            drop(permit);
                            continue;
                        }
                    };
                    let Some(event_type) =
                        WorkerEventHandler::event_type_for_subscription(&topic_name)
                            .map(str::to_string)
                    else {
                        tracing::warn!(
                            topic = %topic_name,
                            "SQS pull message targets unsupported Talon topic; deleting message"
                        );
                        let _ = client
                            .delete_message()
                            .queue_url(&queue_url)
                            .receipt_handle(receipt_handle)
                            .send()
                            .await;
                        drop(permit);
                        continue;
                    };
                    let body = match message.body() {
                        Some(body) => body,
                        None => {
                            let _ = client
                                .delete_message()
                                .queue_url(&queue_url)
                                .receipt_handle(receipt_handle)
                                .send()
                                .await;
                            drop(permit);
                            continue;
                        }
                    };
                    let payload = match general_purpose::STANDARD.decode(body) {
                        Ok(payload) => payload,
                        Err(err) => {
                            tracing::warn!(event_type = %event_type, topic = %topic_name, error = %err, "SQS pull message body was not a Talon base64 payload");
                            let _ = client
                                .delete_message()
                                .queue_url(&queue_url)
                                .receipt_handle(receipt_handle)
                                .send()
                                .await;
                            drop(permit);
                            continue;
                        }
                    };
                    let handler = handler.clone();
                    let client = client.clone();
                    let queue_url = queue_url.clone();
                    let event_type = event_type.clone();
                    let cancellation_token = cancellation_token.clone();
                    in_flight.spawn(async move {
                        let _permit = permit;
                        let ack_receipt_handle = receipt_handle.clone();
                        let heartbeat_receipt_handle = receipt_handle.clone();
                        let nack_receipt_handle = receipt_handle;
                        let heartbeat = (visibility_timeout_seconds > 0).then(|| {
                            spawn_sqs_visibility_heartbeat(
                                client.clone(),
                                queue_url.clone(),
                                heartbeat_receipt_handle,
                                visibility_timeout_seconds,
                                event_type.clone(),
                            )
                        });
                        let stop_heartbeat_for_ack =
                            heartbeat.as_ref().map(|(stop, _)| stop.clone());
                        let stop_heartbeat_for_nack =
                            heartbeat.as_ref().map(|(stop, _)| stop.clone());
                        handle_pull_message(
                            &event_type,
                            &cancellation_token,
                            &cancellation_token,
                            || handler.dispatch(Some(&event_type), &payload),
                            || async {
                                if let Some(stop_heartbeat) = stop_heartbeat_for_ack {
                                    stop_heartbeat.cancel();
                                }
                                client
                                    .delete_message()
                                    .queue_url(&queue_url)
                                    .receipt_handle(ack_receipt_handle)
                                    .send()
                                    .await
                                    .map(|_| ())
                            },
                            || async {
                                if let Some(stop_heartbeat) = stop_heartbeat_for_nack {
                                    stop_heartbeat.cancel();
                                }
                                client
                                    .change_message_visibility()
                                    .queue_url(&queue_url)
                                    .receipt_handle(nack_receipt_handle)
                                    .visibility_timeout(0)
                                    .send()
                                    .await
                                    .map(|_| ())
                            },
                        )
                        .await;
                        if let Some((stop_heartbeat, heartbeat)) = heartbeat {
                            stop_heartbeat.cancel();
                            let _ = heartbeat.await;
                        }
                    });
                }
            }
        }

        tracing::info!(
            in_flight = in_flight.len(),
            "SQS pull dispatch shutting down; waiting for in-flight messages"
        );
        while let Some(result) = in_flight.join_next().await {
            if let Err(err) = result {
                tracing::warn!(error = %err, "SQS pull dispatch task failed during shutdown");
            }
        }
        Ok(())
    }
}

#[cfg(feature = "aws")]
fn sqs_message_topic(message: &aws_sdk_sqs::types::Message) -> Option<String> {
    message
        .message_attributes()
        .and_then(|attributes| attributes.get(TALON_TOPIC_ATTRIBUTE))
        .and_then(|attribute| attribute.string_value())
        .map(str::to_string)
}

#[cfg(feature = "aws")]
fn spawn_sqs_visibility_heartbeat(
    client: aws_sdk_sqs::Client,
    queue_url: String,
    receipt_handle: String,
    visibility_timeout_seconds: i32,
    event_type: String,
) -> (CancellationToken, JoinHandle<()>) {
    let stop_token = CancellationToken::new();
    let task_stop_token = stop_token.clone();
    let interval = std::time::Duration::from_secs((visibility_timeout_seconds as u64 / 2).max(1));
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = task_stop_token.cancelled() => break,
                _ = tokio::time::sleep(interval) => {}
            }
            if task_stop_token.is_cancelled() {
                break;
            }
            if let Err(err) = client
                .change_message_visibility()
                .queue_url(&queue_url)
                .receipt_handle(&receipt_handle)
                .visibility_timeout(visibility_timeout_seconds)
                .send()
                .await
            {
                tracing::warn!(event_type = %event_type, error = %err, "failed to extend SQS message visibility");
            }
        }
    });
    (stop_token, task)
}

async fn run_pull_subscription_with_backend(
    backend: &dyn PullSubscriptionBackend,
    pull_handler: WorkerEventHandler,
    spec: ResolvedPullSubscriptionSpec,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let fq_topic = spec.topic_name.clone();
    let fq_subscription = spec.subscription_name.clone();
    let event_type = spec.event_type.clone();

    backend.ensure_topic().await.map_err(|err| {
        anyhow::anyhow!(
            "Failed to create or inspect PubSub topic for worker subscription {}: {}",
            fq_topic,
            err
        )
    })?;
    backend.ensure_subscription().await.map_err(|err| {
        anyhow::anyhow!(
            "Failed to create or inspect PubSub subscription for worker {}: {}",
            fq_subscription,
            err
        )
    })?;
    backend
        .receive(pull_handler, event_type, cancellation_token)
        .await
        .map_err(|err| {
            anyhow::anyhow!(
                "PubSub receive loop exited with error for {}: {}",
                fq_subscription,
                err
            )
        })?;
    Ok(())
}

async fn run_pull_subscription_loop<F, Fut>(
    mut build_backend: F,
    pull_handler: WorkerEventHandler,
    spec: ResolvedPullSubscriptionSpec,
    shutdown_token: CancellationToken,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Box<dyn PullSubscriptionBackend>>>,
{
    let fq_topic = spec.topic_name.clone();
    let fq_subscription = spec.subscription_name.clone();
    let mut attempts = 0u32;

    loop {
        let backend = loop {
            match build_backend().await {
                Ok(backend) => break backend,
                Err(e) => {
                    let backoff = next_pull_error_backoff(&mut attempts, std::time::Duration::ZERO);
                    tracing::error!(
                        topic = %fq_topic,
                        subscription = %fq_subscription,
                        attempt = attempts,
                        error = ?e,
                        "Failed to initialize PubSub client for worker subscription"
                    );
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }
            }
        };
        let receive_started_at = std::time::Instant::now();

        match run_pull_subscription_with_backend(
            backend.as_ref(),
            pull_handler.clone(),
            spec.clone(),
            shutdown_token.child_token(),
        )
        .await
        {
            Ok(()) => {
                tracing::warn!(
                    topic = %fq_topic,
                    subscription = %fq_subscription,
                    "PubSub receive loop exited normally"
                );
                if shutdown_token.is_cancelled() {
                    return;
                }
                attempts = 0;
                let reconnect_delay = next_pull_reconnect_delay();
                tokio::select! {
                    _ = shutdown_token.cancelled() => return,
                    _ = tokio::time::sleep(reconnect_delay) => {}
                }
            }
            Err(e) => {
                let backoff = next_pull_error_backoff(&mut attempts, receive_started_at.elapsed());
                tracing::error!(
                    topic = %fq_topic,
                    subscription = %fq_subscription,
                    attempt = attempts,
                    error = ?e,
                    "PubSub receive loop exited with error"
                );
                tokio::select! {
                    _ = shutdown_token.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
        }
    }
}

fn spawn_pull_subscription_task(
    pull_handler: WorkerEventHandler,
    project_id: String,
    spec: ResolvedPullSubscriptionSpec,
    shutdown_token: CancellationToken,
) -> JoinHandle<()> {
    let ResolvedPullSubscriptionSpec {
        topic_name,
        subscription_name,
        event_type,
    } = spec;
    tokio::spawn(async move {
        let spec = ResolvedPullSubscriptionSpec {
            topic_name: topic_name.clone(),
            subscription_name: subscription_name.clone(),
            event_type,
        };
        let broker_driver = message_broker_driver(pull_handler.config.as_ref())
            .unwrap_or("gcp_pubsub")
            .to_string();
        let config = pull_handler.config.clone();
        run_pull_subscription_loop(
            || {
                let project_id = project_id.clone();
                let topic_name = topic_name.clone();
                let subscription_name = subscription_name.clone();
                let config = config.clone();
                let broker_driver = broker_driver.clone();
                async move {
                    match broker_driver.as_str() {
                        "local_socket" => {
                            let default_root = config
                                .control_plane
                                .as_ref()
                                .and_then(|cp| cp.database.as_ref())
                                .filter(|db| {
                                    db.driver == "sqlite" && !db.data_dir.trim().is_empty()
                                })
                                .map(|db| PathBuf::from(db.data_dir.trim()));
                            let socket_path = configured_local_socket_path(default_root.as_deref());
                            Ok::<Box<dyn PullSubscriptionBackend>, anyhow::Error>(Box::new(
                                LocalSocketPullSubscriptionBackend::new(
                                    socket_path,
                                    topic_name,
                                    subscription_name,
                                )
                                .await?,
                            ))
                        }
                        #[cfg(feature = "aws")]
                        "sqs" => Ok::<Box<dyn PullSubscriptionBackend>, anyhow::Error>(Box::new(
                            SqsPullSubscriptionBackend::new(topic_name, subscription_name).await?,
                        )),
                        #[cfg(not(feature = "aws"))]
                        "sqs" => Err(anyhow::anyhow!(
                            "SQS pull subscriptions are not enabled in this build"
                        )),
                        _ => Ok::<Box<dyn PullSubscriptionBackend>, anyhow::Error>(Box::new(
                            GcpPullSubscriptionBackend::new(
                                project_id,
                                topic_name,
                                subscription_name,
                            )
                            .await?,
                        )),
                    }
                }
            },
            pull_handler,
            spec,
            shutdown_token,
        )
        .await;
    })
}

fn maybe_spawn_pull_subscriptions<F>(
    handler: WorkerEventHandler,
    pull_mode: bool,
    project_id: String,
    shutdown_token: CancellationToken,
    mut spawn: F,
) -> Vec<JoinHandle<()>>
where
    F: FnMut(
        WorkerEventHandler,
        String,
        ResolvedPullSubscriptionSpec,
        CancellationToken,
    ) -> JoinHandle<()>,
{
    if !pull_mode {
        return Vec::new();
    }

    let use_local_socket = matches!(
        message_broker_driver(handler.config.as_ref()),
        Some("local_socket")
    );
    let use_sqs = matches!(message_broker_driver(handler.config.as_ref()), Some("sqs"));
    tracing::info!(
        transport = if use_local_socket {
            "local_socket"
        } else if use_sqs {
            "sqs"
        } else {
            "gcp_pubsub"
        },
        "Starting worker background subscriptions"
    );
    let specs = if use_sqs {
        sqs_subscription_specs()
    } else if use_local_socket {
        local_socket_subscription_specs()
    } else {
        resolved_pull_subscription_specs(&project_id)
    };
    let mut tasks = Vec::new();
    for spec in specs {
        tasks.push(spawn(
            handler.clone(),
            project_id.clone(),
            spec,
            shutdown_token.child_token(),
        ));
    }
    tasks
}

async fn join_pull_subscription_tasks(tasks: Vec<JoinHandle<()>>) {
    for mut task in tasks {
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await {
            Ok(_) => {}
            Err(_) => {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

async fn serve_worker_http(
    handler: WorkerEventHandler,
    port: String,
    shutdown_token: CancellationToken,
) -> Result<()> {
    let pubsub_push_authenticator = Arc::new(PubSubPushAuthenticator::from_env(pull_mode_enabled(
        |name| std::env::var(name).ok(),
    )));
    #[cfg(unix)]
    if let Some(socket_path) = configured_worker_unix_socket_path()? {
        return serve_worker_unix(
            handler,
            pubsub_push_authenticator,
            socket_path,
            shutdown_token,
        )
        .await;
    }

    let app = worker_router_with_push_auth(handler, pubsub_push_authenticator);
    tracing::info!(
        port = %port,
        "Worker listening for Push events / Health checks on 0.0.0.0:{}",
        port
    );
    let listener = tokio::net::TcpListener::bind(worker_bind_addr(&port)).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_token.cancelled_owned())
        .await?;
    Ok(())
}

#[cfg(unix)]
fn configured_worker_unix_socket_path() -> Result<Option<PathBuf>> {
    let Ok(raw_url) = std::env::var("TALON_WORKER_ENDPOINT_URL") else {
        return Ok(None);
    };
    let raw_url = raw_url.trim();
    if raw_url.is_empty() {
        return Ok(None);
    }
    let url = Url::parse(raw_url)?;
    if url.scheme() != "unix" {
        return Ok(None);
    }
    let path = urlencoding::decode(url.path())?.into_owned();
    if path.trim().is_empty() {
        anyhow::bail!("unix TALON_WORKER_ENDPOINT_URL is missing a socket path");
    }
    Ok(Some(PathBuf::from(path)))
}

#[cfg(unix)]
async fn prepare_worker_unix_socket(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.file_type().is_socket() => {
            tokio::fs::remove_file(path).await?;
        }
        Ok(_) => {
            anyhow::bail!(
                "refusing to replace non-socket worker endpoint path {}",
                path.display()
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

#[cfg(unix)]
async fn serve_worker_unix(
    handler: WorkerEventHandler,
    pubsub_push_authenticator: Arc<PubSubPushAuthenticator>,
    socket_path: PathBuf,
    shutdown_token: CancellationToken,
) -> Result<()> {
    prepare_worker_unix_socket(&socket_path).await?;
    let listener = UnixListener::bind(&socket_path)?;
    let app = worker_router_with_push_auth(handler, pubsub_push_authenticator);
    let builder = HyperServerBuilder::new(TokioExecutor::new());
    let graceful = GracefulShutdown::new();
    tracing::info!(
        socket_path = %socket_path.display(),
        "Worker listening for Push events / Health checks on Unix socket"
    );

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(err) => {
                        tracing::warn!(error = %err, "worker Unix socket accept failed");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let app = app.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let app = app.clone();
                    async move {
                        let request = request.map(Body::new);
                        Ok::<_, Infallible>(app.oneshot(request).await?)
                    }
                });
                let connection = builder
                    .serve_connection_with_upgrades(TokioIo::new(stream), service);
                let connection = graceful.watch(connection.into_owned());
                tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        tracing::warn!(error = %err, "worker Unix socket connection failed");
                    }
                });
            }
            _ = shutdown_token.cancelled() => {
                break;
            }
        }
    }

    drop(listener);
    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
            tracing::warn!(
                socket_path = %socket_path.display(),
                "worker Unix socket graceful shutdown timed out"
            );
        }
    }
    if let Err(err) = tokio::fs::remove_file(&socket_path).await {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                socket_path = %socket_path.display(),
                error = %err,
                "failed to remove worker Unix socket"
            );
        }
    }
    Ok(())
}

async fn run_worker_with<FGet, FSpawn, FServe, Fut, FShutdown>(
    cp: Arc<ControlPlane>,
    config: Arc<Config>,
    scheduler_authenticator: Arc<SchedulerRequestAuthenticator>,
    env_get: FGet,
    spawn: FSpawn,
    serve: FServe,
    shutdown: FShutdown,
) -> Result<()>
where
    FGet: Fn(&str) -> Option<String>,
    FSpawn: Fn(WorkerEventHandler, bool, String, CancellationToken) -> Vec<JoinHandle<()>>,
    FServe: Fn(WorkerEventHandler, String, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
    FShutdown: std::future::Future,
{
    let worker_id = talon::worker::registration::worker_id();
    let fanout_hub = Arc::new(talon::worker::fanout::FanoutHub::new());
    let handler = build_worker_handler(
        cp,
        config,
        scheduler_authenticator,
        worker_id.clone(),
        fanout_hub,
    );
    let pull_mode = pull_mode_enabled(&env_get);
    let project_id = pubsub_project_id(&env_get);
    let port = worker_port(&env_get);
    let endpoints = talon::worker::registration::discover_worker_endpoints(&env_get, &port).await?;
    let shutdown_token = CancellationToken::new();
    let worker_registration =
        talon::worker::registration::WorkerRegistration::new(worker_id, env!("CARGO_PKG_VERSION"))
            .with_endpoints(endpoints);
    let heartbeat_task = tokio::spawn(talon::worker::registration::run_worker_heartbeat(
        handler.cp.clone(),
        worker_registration,
        shutdown_token.child_token(),
    ));
    let pull_tasks = spawn(
        handler.clone(),
        pull_mode,
        project_id,
        shutdown_token.child_token(),
    );
    tokio::pin!(shutdown);
    let serve_future = serve(handler, port, shutdown_token.child_token());
    tokio::pin!(serve_future);
    let result = tokio::select! {
        res = &mut serve_future => res,
        _ = &mut shutdown => {
            tracing::info!("Shutting down worker...");
            shutdown_token.cancel();
            serve_future.await
        }
    };
    shutdown_token.cancel();
    join_pull_subscription_tasks(pull_tasks).await;
    join_pull_subscription_tasks(vec![heartbeat_task]).await;
    result
}

async fn run_worker_main_with<
    FLoad,
    FBuildCp,
    FBuildCpFuture,
    FBuildAuth,
    FBuildAuthFuture,
    FGet,
    FSpawn,
    FServe,
    Fut,
    FShutdown,
>(
    load_config: FLoad,
    build_cp: FBuildCp,
    build_auth: FBuildAuth,
    env_get: FGet,
    spawn: FSpawn,
    serve: FServe,
    shutdown: FShutdown,
) -> Result<()>
where
    FLoad: FnOnce() -> Result<Arc<Config>>,
    FBuildCp: FnOnce(&Arc<Config>) -> FBuildCpFuture,
    FBuildCpFuture: std::future::Future<Output = Result<Arc<ControlPlane>>>,
    FBuildAuth: FnOnce(&Arc<Config>) -> FBuildAuthFuture,
    FBuildAuthFuture: std::future::Future<Output = Result<Arc<SchedulerRequestAuthenticator>>>,
    FGet: Fn(&str) -> Option<String>,
    FSpawn: Fn(WorkerEventHandler, bool, String, CancellationToken) -> Vec<JoinHandle<()>>,
    FServe: Fn(WorkerEventHandler, String, CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
    FShutdown: std::future::Future,
{
    let config = load_config()?;
    talon::security::platform_jwt::load_key()?;
    talon::security::platform_jwt::issuer()?;
    let cp = build_cp(&config).await?;
    let scheduler_authenticator = build_auth(&config).await?;
    run_worker_with(
        cp,
        config,
        scheduler_authenticator,
        env_get,
        spawn,
        serve,
        shutdown,
    )
    .await
}

async fn push_webhook(
    _authorized: AuthorizedPubSubPush,
    State(state): State<PushWebhookState>,
    body: Bytes,
) -> impl IntoResponse {
    if let Ok(parsed) = serde_json::from_slice::<GcpPushPayload>(&body) {
        use base64::engine::general_purpose;
        use base64::Engine as _;
        tracing::debug!(
            message_id = %parsed.message.message_id,
            subscription = %parsed.subscription,
            "Received authenticated Pub/Sub push webhook"
        );
        if let Ok(raw_bytes) = general_purpose::STANDARD.decode(&parsed.message.data) {
            let event_type = WorkerEventHandler::event_type_for_subscription(&parsed.subscription);
            match state.handler.dispatch(event_type, &raw_bytes).await {
                Ok(_) => axum::http::StatusCode::OK,
                Err(e) => {
                    tracing::error!(
                        message_id = %parsed.message.message_id,
                        error = %e,
                        "Failed to handle push event"
                    );
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }
        } else {
            axum::http::StatusCode::BAD_REQUEST
        }
    } else {
        tracing::warn!("Could not decode payload as GcpPushPayload");
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    }
}

async fn schedule_fire(
    State(handler): State<WorkerEventHandler>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(err) = handler.scheduler_authenticator.authorize(&headers).await {
        tracing::warn!(error = %err, "Rejected scheduler wakeup request");
        return axum::http::StatusCode::UNAUTHORIZED;
    }

    let payload = match talon::worker::decode_scheduler_fire_payload(&body) {
        Ok(payload) => payload,
        Err(err) => {
            tracing::warn!(error = %err, "Invalid scheduler wakeup payload");
            return axum::http::StatusCode::BAD_REQUEST;
        }
    };

    match handler.handle_scheduler_fire_payload_value(payload).await {
        Ok(_) => axum::http::StatusCode::OK,
        Err(err) => {
            tracing::error!(error = %err, "Failed to process scheduler wakeup");
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

fn main() -> Result<()> {
    // The Monty pool invokes this binary with `subprocess`; handle that mode
    // before Tokio, telemetry, profiling, or Talon configuration initialize.
    if let Some(status) = talon::monty::run_if_requested() {
        std::process::exit(status);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(worker_thread_stack_size(|name| std::env::var(name).ok()))
        .build()?
        .block_on(worker_main())
}

async fn worker_main() -> Result<()> {
    talon::security::install_jwt_crypto_provider();
    talon::security::install_rustls_crypto_provider();
    let _telemetry_guard = talon::observability::telemetry::init_from_env("talon-worker")?;
    talon::observability::profiling::init_cpu_profiler_from_env(|name| std::env::var(name).ok())?;
    talon::observability::profiling::init_heap_profiler_from_env(|name| std::env::var(name).ok())?;
    tracing::info!("Starting Talon Worker Engine...");
    tracing::info!("Connecting to control plane services...");
    run_worker_main_with(
        || Ok(Arc::new(Config::load_default()?)),
        |config| {
            let config = Arc::clone(config);
            async move { Ok(Arc::new(build_control_plane(&config).await?)) }
        },
        |config| {
            let config = Arc::clone(config);
            async move {
                Ok(Arc::new(
                    SchedulerRequestAuthenticator::from_config(&config).await?,
                ))
            }
        },
        |name| std::env::var(name).ok(),
        |pull_handler, pull_mode, project_id, shutdown_token| {
            maybe_spawn_pull_subscriptions(
                pull_handler,
                pull_mode,
                project_id,
                shutdown_token,
                spawn_pull_subscription_task,
            )
        },
        |handler, port, shutdown| async move { serve_worker_http(handler, port, shutdown).await },
        signal::ctrl_c(),
    )
    .await
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use crate::talon;

    use super::build_worker_handler;
    use super::fully_qualified_subscription;
    use super::fully_qualified_topic;
    use super::handle_pull_message;
    use super::maybe_spawn_pull_subscriptions;
    use super::next_pull_error_backoff;
    use super::next_pull_reconnect_delay;
    use super::pubsub_project_id;
    use super::pull_mode_enabled;
    use super::pull_subscription_specs;
    use super::push_webhook;
    use super::resolved_pull_subscription_specs;
    use super::run_pull_subscription_loop;
    use super::run_pull_subscription_with_backend;
    use super::run_worker_main_with;
    use super::run_worker_with;
    use super::schedule_fire;
    use super::serve_worker_http;
    use super::session_dispatch_concurrency;
    use super::worker_bind_addr;
    use super::worker_port;
    use super::worker_router;
    use super::worker_router_with_push_auth;
    use super::AuthorizedPubSubPush;
    use super::PullSubscriptionBackend;
    use super::PushWebhookState;
    use super::ResolvedPullSubscriptionSpec;
    use super::DEFAULT_WORKER_THREAD_STACK_SIZE_BYTES;
    use super::HEALTHY_PULL_RUNTIME_RESET;
    use anyhow::Result;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::header;
    use axum::http::HeaderMap;
    use axum::http::HeaderValue;
    use axum::http::Method;
    use axum::http::Request;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use base64::engine::general_purpose;
    use base64::Engine as _;
    use futures::StreamExt;
    use prost::Message;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;
    use talon::config::Config;
    use talon::control::events::LifecycleEvent;
    use talon::control::keys;
    use talon::control::topics;
    use talon::control::ControlPlane;
    use talon::control::KeyValueStore;
    use talon::control::MessagePublisher;
    use talon::control::ProtoKeyValueStoreExt;
    use talon::protocol::resources_proto;
    use talon::security::platform_jwt;
    use talon::test_support::EmptyPubSub;
    use talon::test_support::MockKvStore;
    use talon::worker::mcp_registry::McpRegistry;
    use talon::worker::scheduler_auth::PubSubPushAuthenticator;
    use talon::worker::scheduler_auth::SchedulerRequestAuthenticator;
    use talon::worker::WorkerEventHandler;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    const TEST_RSA_PRIVATE_KEY: &str = include_str!("../control/security/test_rsa_private_key.pem");

    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(previous) = &self.previous {
                    std::env::set_var(self.key, previous);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    fn handler_with_auth(authenticator: SchedulerRequestAuthenticator) -> WorkerEventHandler {
        WorkerEventHandler {
            cp: Arc::new(ControlPlane::noop()),
            config: Arc::new(Config::default()),
            mcp_registry: Arc::new(McpRegistry::new()),
            scheduler_authenticator: Arc::new(authenticator),
            worker_id: "test-worker".to_string(),
            fanout_hub: Arc::new(talon::worker::fanout::FanoutHub::new()),
            session_cancellations: Arc::new(
                talon::worker::session_control::SessionCancellationRegistry::default(),
            ),
        }
    }

    #[derive(Default)]
    struct FakePullBackend {
        calls: std::sync::Mutex<Vec<&'static str>>,
        fail_topic: bool,
        fail_subscription: bool,
        fail_receive: bool,
        cancel_on_receive: bool,
        cancel_token: Option<CancellationToken>,
    }

    #[async_trait::async_trait]
    impl PullSubscriptionBackend for FakePullBackend {
        async fn ensure_topic(&self) -> Result<()> {
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .push("topic");
            if self.fail_topic {
                anyhow::bail!("topic failed");
            }
            Ok(())
        }

        async fn ensure_subscription(&self) -> Result<()> {
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .push("subscription");
            if self.fail_subscription {
                anyhow::bail!("subscription failed");
            }
            Ok(())
        }

        async fn receive(
            &self,
            _handler: WorkerEventHandler,
            _event_type: String,
            _cancellation_token: tokio_util::sync::CancellationToken,
        ) -> Result<()> {
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .push("receive");
            if self.cancel_on_receive {
                _cancellation_token.cancel();
            }
            if let Some(token) = &self.cancel_token {
                token.cancel();
            }
            if self.fail_receive {
                anyhow::bail!("receive failed");
            }
            Ok(())
        }
    }

    fn schedule_with_next_run(revision: u64, next_run_at: i64) -> resources_proto::Schedule {
        talon::control::resource_model::schedule(
            "default",
            "nightly",
            resources_proto::ScheduleSpec {
                kind: "every".to_string(),
                cron: String::new(),
                interval_seconds: 600,
                run_at: String::new(),
                timezone: String::new(),
                target: Some(resources_proto::ScheduleTarget {
                    agent: "assistant".to_string(),
                    workflow: String::new(),
                    session_mode: "reuse".to_string(),
                    session_id: "session-1".to_string(),
                }),
                input_message: "Run".to_string(),
                input_json: String::new(),
                enabled: true,
            },
            resources_proto::ScheduleStatus {
                observed_generation: 0,
                phase: String::new(),
                conditions: Vec::new(),
                revision,
                next_run_at: Some(next_run_at),
                backend_handle: None,
                backend_armed: false,
                last_run_at: None,
                last_session_id: None,
                last_error: None,
                claimed_run_at: None,
                claim_expires_at: None,
                recent_events: Vec::new(),
            },
            HashMap::new(),
        )
    }

    #[test]
    fn worker_helpers_use_defaults_and_presence_checks() {
        assert_eq!(worker_port(|_| None), "8081");
        assert_eq!(worker_port(|_| Some("9090".to_string())), "9090");
        assert!(!pull_mode_enabled(|_| None));
        assert!(pull_mode_enabled(|_| Some(String::new())));
        assert_eq!(
            session_dispatch_concurrency(|_| None),
            super::DEFAULT_SESSION_DISPATCH_CONCURRENCY
        );
        assert_eq!(
            session_dispatch_concurrency(|name| match name {
                "TALON_WORKER_SESSION_CONCURRENCY" => Some("8".to_string()),
                _ => None,
            }),
            8
        );
        assert_eq!(
            session_dispatch_concurrency(|name| match name {
                "TALON_WORKER_SESSION_CONCURRENCY" => Some("0".to_string()),
                _ => None,
            }),
            super::DEFAULT_SESSION_DISPATCH_CONCURRENCY
        );
        assert_eq!(
            session_dispatch_concurrency(|name| match name {
                "TALON_WORKER_SESSION_CONCURRENCY" => Some("not-a-number".to_string()),
                _ => None,
            }),
            super::DEFAULT_SESSION_DISPATCH_CONCURRENCY
        );
        assert_eq!(
            super::worker_thread_stack_size(|_| None),
            DEFAULT_WORKER_THREAD_STACK_SIZE_BYTES
        );
        assert_eq!(
            super::worker_thread_stack_size(|name| match name {
                "TALON_WORKER_THREAD_STACK_SIZE_BYTES" => Some("524288".to_string()),
                _ => None,
            }),
            DEFAULT_WORKER_THREAD_STACK_SIZE_BYTES
        );
        assert_eq!(
            super::worker_thread_stack_size(|name| match name {
                "TALON_WORKER_THREAD_STACK_SIZE_BYTES" => Some("16777216".to_string()),
                _ => None,
            }),
            16 * 1024 * 1024
        );
        assert_eq!(pubsub_project_id(|_| None), "talon-local");
        assert_eq!(
            pubsub_project_id(|_| Some("project-123".to_string())),
            "project-123"
        );
    }

    #[test]
    fn pull_mode_helpers_cover_specs_and_qualified_names() {
        let specs = pull_subscription_specs();
        assert_eq!(specs.len(), 4);
        assert_eq!(
            specs[0].topic_name,
            talon::control::topics::SESSION_DISPATCH_TOPIC
        );
        assert_eq!(specs[1].event_type, "resource_lifecycle");
        assert_eq!(
            specs[2].topic_name,
            talon::control::topics::WORKFLOW_DISPATCH_TOPIC
        );
        assert_eq!(specs[2].event_type, "workflow_dispatch");
        assert_eq!(
            specs[3].topic_name,
            talon::control::topics::INDEX_EVENTS_TOPIC
        );
        assert_eq!(specs[3].subscription_name, "talon-index-events-sub");
        assert_eq!(specs[3].event_type, "index");

        assert_eq!(
            fully_qualified_topic("demo", "events"),
            "projects/demo/topics/events"
        );
        assert_eq!(
            fully_qualified_topic("demo", "projects/other/topics/events"),
            "projects/other/topics/events"
        );
        assert_eq!(
            fully_qualified_subscription("demo", "events-sub"),
            "projects/demo/subscriptions/events-sub"
        );
        assert_eq!(
            fully_qualified_subscription("demo", "projects/other/subscriptions/events-sub"),
            "projects/other/subscriptions/events-sub"
        );
        assert_eq!(worker_bind_addr("8081"), "0.0.0.0:8081");
    }

    #[test]
    fn pull_retry_helpers_cover_reconnect_and_healthy_resets() {
        let mut attempts = 0;
        assert_eq!(
            next_pull_error_backoff(&mut attempts, std::time::Duration::ZERO),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(attempts, 1);
        assert_eq!(
            next_pull_error_backoff(&mut attempts, std::time::Duration::ZERO),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(attempts, 2);

        assert_eq!(
            next_pull_error_backoff(
                &mut attempts,
                HEALTHY_PULL_RUNTIME_RESET + std::time::Duration::from_millis(1),
            ),
            std::time::Duration::from_secs(2)
        );
        assert_eq!(attempts, 1);

        assert_eq!(
            next_pull_reconnect_delay(),
            std::time::Duration::from_secs(1)
        );
        attempts = 0;
        assert_eq!(attempts, 0);
    }

    #[tokio::test]
    async fn resolved_pull_specs_and_handler_builder_cover_startup_wiring() {
        let specs = resolved_pull_subscription_specs("demo");
        assert_eq!(specs.len(), 4);
        assert_eq!(
            specs[0].topic_name,
            "projects/demo/topics/talon.session.dispatch"
        );
        assert_eq!(
            specs[1].subscription_name,
            "projects/demo/subscriptions/talon-resource-lifecycle-sub"
        );
        assert_eq!(
            specs[2].subscription_name,
            "projects/demo/subscriptions/talon-workflow-dispatch-sub"
        );
        assert_eq!(
            specs[3].topic_name,
            "projects/demo/topics/talon.index.events"
        );
        assert_eq!(
            specs[3].subscription_name,
            "projects/demo/subscriptions/talon-index-events-sub"
        );

        let cp = Arc::new(ControlPlane::noop());
        let config = Arc::new(Config::default());
        let auth = Arc::new(SchedulerRequestAuthenticator::deny_all());
        let fanout_hub = Arc::new(talon::worker::fanout::FanoutHub::new());
        let handler = build_worker_handler(
            cp.clone(),
            config.clone(),
            auth.clone(),
            "worker-test".to_string(),
            fanout_hub.clone(),
        );
        assert!(Arc::ptr_eq(&handler.cp, &cp));
        assert!(Arc::ptr_eq(&handler.config, &config));
        assert!(Arc::ptr_eq(&handler.scheduler_authenticator, &auth));
        assert_eq!(handler.worker_id, "worker-test");
        assert!(Arc::ptr_eq(&handler.fanout_hub, &fanout_hub));
        assert!(handler.session_cancellations.is_empty().await);
    }

    #[tokio::test]
    async fn mock_control_plane_helpers_cover_storage_and_pubsub_branches() {
        let kv = MockKvStore::default();
        let missing = keys::agent("root", "missing");
        let a = keys::agent("root", "a");
        let b = keys::agent("root", "b");
        let c = keys::agent("other", "c");
        let new = keys::agent("root", "new");
        let list = keys::agent_prefix("root");
        assert_eq!(kv.get(&missing).await.unwrap(), None);

        kv.set(&a, b"one").await.unwrap();
        kv.set(&b, b"two").await.unwrap();
        kv.set(&c, b"three").await.unwrap();
        assert_eq!(kv.get(&a).await.unwrap(), Some(b"one".to_vec()));

        assert!(kv.compare_and_swap(&new, None, b"created").await.unwrap());
        assert!(kv
            .compare_and_swap(&a, Some(b"one"), b"updated")
            .await
            .unwrap());
        assert!(!kv
            .compare_and_swap(&a, Some(b"wrong"), b"nope")
            .await
            .unwrap());

        let keys = kv.list_keys(&list, None).await.unwrap();
        assert_eq!(keys, vec![a.clone(), b.clone(), new.clone()]);

        kv.delete(&b).await.unwrap();
        assert_eq!(kv.get(&b).await.unwrap(), None);

        let pubsub = EmptyPubSub;
        pubsub.publish("topic", b"payload").await.unwrap();
        let items = pubsub
            .subscribe("topic")
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn maybe_spawn_pull_subscriptions_respects_pull_mode_and_emits_specs() {
        let handler = handler_with_auth(SchedulerRequestAuthenticator::deny_all());
        let spawned = std::sync::Mutex::new(Vec::<(String, String, String)>::new());

        maybe_spawn_pull_subscriptions(
            handler.clone(),
            false,
            "demo".to_string(),
            CancellationToken::new(),
            |_h, project_id, spec, _shutdown_token| {
                spawned.lock().expect("spawned lock poisoned").push((
                    project_id,
                    spec.topic_name,
                    spec.subscription_name,
                ));
                tokio::spawn(async {})
            },
        );
        assert!(spawned.lock().expect("spawned lock poisoned").is_empty());

        maybe_spawn_pull_subscriptions(
            handler,
            true,
            "demo".to_string(),
            CancellationToken::new(),
            |_h, project_id, spec, _shutdown_token| {
                spawned.lock().expect("spawned lock poisoned").push((
                    project_id,
                    spec.topic_name,
                    spec.subscription_name,
                ));
                tokio::spawn(async {})
            },
        );
        let spawned = spawned.lock().expect("spawned lock poisoned");
        assert_eq!(spawned.len(), 4);
        assert!(spawned
            .iter()
            .all(|(project_id, _, _)| project_id == "demo"));
        assert!(spawned[0].1.starts_with("projects/demo/topics/"));
        assert!(spawned[0].2.starts_with("projects/demo/subscriptions/"));
        assert!(spawned.iter().any(|(_, topic, subscription)| {
            topic == "projects/demo/topics/talon.index.events"
                && subscription == "projects/demo/subscriptions/talon-index-events-sub"
        }));
    }

    #[tokio::test]
    async fn maybe_spawn_pull_subscriptions_uses_local_socket_specs_when_configured() {
        let mut config = Config::default();
        config.control_plane = Some(talon::config::proto::ControlPlaneConfig {
            database: Some(talon::config::proto::DatabaseConfig {
                data_dir: String::new(),
                driver: "sqlite".to_string(),
                url: None,
                auth_mode: String::new(),
            }),
            message_broker: Some(talon::config::proto::MessageBrokerConfig {
                driver: "local_socket".to_string(),
            }),
            scheduler: None,
            object_store: None,
            documents: None,
        });
        let handler = WorkerEventHandler {
            cp: Arc::new(ControlPlane::noop()),
            config: Arc::new(config),
            mcp_registry: Arc::new(McpRegistry::new()),
            scheduler_authenticator: Arc::new(SchedulerRequestAuthenticator::deny_all()),
            worker_id: "test-worker".to_string(),
            fanout_hub: Arc::new(talon::worker::fanout::FanoutHub::new()),
            session_cancellations: Arc::new(
                talon::worker::session_control::SessionCancellationRegistry::default(),
            ),
        };
        let spawned = std::sync::Mutex::new(Vec::<(String, String, String)>::new());

        maybe_spawn_pull_subscriptions(
            handler,
            true,
            "demo".to_string(),
            CancellationToken::new(),
            |_h, project_id, spec, _shutdown_token| {
                spawned.lock().expect("spawned lock poisoned").push((
                    project_id,
                    spec.topic_name,
                    spec.subscription_name,
                ));
                tokio::spawn(async {})
            },
        );
        let spawned = spawned.lock().expect("spawned lock poisoned");
        assert_eq!(spawned.len(), 4);
        assert_eq!(spawned[0].0, "demo");
        assert_eq!(spawned[0].1, talon::control::topics::SESSION_DISPATCH_TOPIC);
        assert_eq!(spawned[0].2, "talon-session-dispatch-sub");
        assert_eq!(spawned[3].1, topics::INDEX_EVENTS_TOPIC);
        assert_eq!(spawned[3].2, "talon-index-events-sub");
    }

    #[tokio::test]
    async fn maybe_spawn_pull_subscriptions_uses_sqs_specs_when_configured() {
        let mut config = Config::default();
        config.control_plane = Some(talon::config::proto::ControlPlaneConfig {
            database: Some(talon::config::proto::DatabaseConfig {
                data_dir: String::new(),
                driver: "dynamodb".to_string(),
                url: None,
                auth_mode: String::new(),
            }),
            message_broker: Some(talon::config::proto::MessageBrokerConfig {
                driver: "sqs".to_string(),
            }),
            scheduler: None,
            object_store: None,
            documents: None,
        });
        let handler = WorkerEventHandler {
            cp: Arc::new(ControlPlane::noop()),
            config: Arc::new(config),
            mcp_registry: Arc::new(McpRegistry::new()),
            scheduler_authenticator: Arc::new(SchedulerRequestAuthenticator::deny_all()),
            worker_id: "test-worker".to_string(),
            fanout_hub: Arc::new(talon::worker::fanout::FanoutHub::new()),
            session_cancellations: Arc::new(
                talon::worker::session_control::SessionCancellationRegistry::default(),
            ),
        };
        let spawned = std::sync::Mutex::new(Vec::<(String, String, String)>::new());

        maybe_spawn_pull_subscriptions(
            handler,
            true,
            "demo".to_string(),
            CancellationToken::new(),
            |_h, project_id, spec, _shutdown_token| {
                spawned.lock().expect("spawned lock poisoned").push((
                    project_id,
                    spec.topic_name,
                    spec.subscription_name,
                ));
                tokio::spawn(async {})
            },
        );
        let spawned = spawned.lock().expect("spawned lock poisoned");
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].0, "demo");
        assert_eq!(spawned[0].1, "talon-sqs-worker-queue");
        assert_eq!(spawned[0].2, "talon-sqs-worker");
    }

    #[tokio::test]
    async fn worker_router_mounts_expected_routes() {
        let app = worker_router(handler_with_auth(SchedulerRequestAuthenticator::deny_all()));

        let get_push = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/pubsub/push")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(get_push.status(), StatusCode::METHOD_NOT_ALLOWED);

        let post_push = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/pubsub/push")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(r#"{"unexpected":true}"#))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(post_push.status(), StatusCode::UNAUTHORIZED);

        let schedule_fire = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/schedules/fire")
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(schedule_fire.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn worker_router_rejects_unauthenticated_and_wrong_audience_grpc_requests() {
        let _env_lock = talon::test_support::async_env_mutex().lock().await;
        let _private_key = EnvGuard::set(
            platform_jwt::TALON_JWT_PRIVATE_KEY_PEM_ENV,
            TEST_RSA_PRIVATE_KEY,
        );
        let _issuer = EnvGuard::set(
            platform_jwt::TALON_JWT_ISSUER_ENV,
            "https://talon.localhost",
        );

        let app = worker_router(handler_with_auth(SchedulerRequestAuthenticator::deny_all()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown.cancelled_owned())
                    .await;
            }
        });

        let endpoint_url = format!("http://{addr}");
        let channel = tonic::transport::Channel::from_shared(endpoint_url)
            .unwrap()
            .connect()
            .await
            .unwrap();

        // Unauthenticated SessionControlService call must be rejected.
        let mut raw_control = talon::protocol::worker_proto::session_control_service_client::SessionControlServiceClient::new(channel.clone());
        let err = raw_control
            .cancel_session_generation(
                talon::protocol::worker_proto::CancelSessionGenerationRequest::default(),
            )
            .await
            .expect_err("unauthenticated SessionControlService call must fail");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // Unauthenticated FanoutService call must be rejected.
        let mut raw_fanout =
            talon::protocol::worker_proto::fanout_service_client::FanoutServiceClient::new(
                channel.clone(),
            );
        let err = raw_fanout
            .stream_session_parts(
                talon::protocol::worker_proto::StreamSessionPartsRequest::default(),
            )
            .await
            .expect_err("unauthenticated FanoutService call must fail");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // Wrong-audience platform JWT with an otherwise complete WorkerGrpcClaims
        // payload (differing only in `aud`) must be rejected.
        let key = platform_jwt::load_key().unwrap();
        let issuer = platform_jwt::issuer().unwrap();
        let now = chrono::Utc::now().timestamp() as usize;
        let gateway_token = key
            .sign(&platform_jwt::WorkerGrpcClaims {
                iss: issuer.clone(),
                sub: "talon-gateway".into(),
                aud: platform_jwt::TALON_GATEWAY_AUDIENCE.into(),
                iat: now,
                exp: now + 300,
            })
            .unwrap();
        let mut wrong_aud_req = tonic::Request::new(
            talon::protocol::worker_proto::CancelSessionGenerationRequest::default(),
        );
        wrong_aud_req.metadata_mut().insert(
            "authorization",
            format!("Bearer {gateway_token}").parse().unwrap(),
        );
        let err = raw_control
            .cancel_session_generation(wrong_aud_req)
            .await
            .expect_err("wrong-audience JWT must fail");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // Valid worker-audience platform JWT must be accepted.
        let worker_token =
            platform_jwt::mint_worker_grpc_token(&key, &issuer, "talon-gateway", 300).unwrap();
        let mut valid_req = tonic::Request::new(
            talon::protocol::worker_proto::CancelSessionGenerationRequest {
                ns: "default".into(),
                agent: "assistant".into(),
                session_id: "s1".into(),
                submission_id: "sub1".into(),
                attempt_id: "att1".into(),
            },
        );
        valid_req.metadata_mut().insert(
            "authorization",
            format!("Bearer {worker_token}").parse().unwrap(),
        );
        let response = raw_control
            .cancel_session_generation(valid_req)
            .await
            .expect("valid worker JWT should succeed");
        assert!(!response.into_inner().cancelled);

        shutdown.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn push_webhook_rejects_unauthenticated_requests_before_body_buffering() {
        let oversized_body = vec![b'x'; 3 * 1024 * 1024];

        let denied_app =
            worker_router(handler_with_auth(SchedulerRequestAuthenticator::deny_all()));
        let denied = denied_app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/pubsub/push")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(oversized_body.clone()))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

        let shared_app = worker_router_with_push_auth(
            handler_with_auth(SchedulerRequestAuthenticator::deny_all()),
            Arc::new(PubSubPushAuthenticator::shared_secret(
                "push-secret".to_string(),
            )),
        );
        let wrong_secret = shared_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/pubsub/push")
                    .header(header::AUTHORIZATION, "Bearer wrong-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(oversized_body.clone()))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(wrong_secret.status(), StatusCode::UNAUTHORIZED);

        // Authenticated oversized bodies still hit Axum's bounded body limit (413).
        let oversized_authed = shared_app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/pubsub/push")
                    .header(header::AUTHORIZATION, "Bearer push-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(oversized_body))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(oversized_authed.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    fn push_state(authenticator: PubSubPushAuthenticator) -> PushWebhookState {
        PushWebhookState {
            handler: handler_with_auth(SchedulerRequestAuthenticator::deny_all()),
            authenticator: Arc::new(authenticator),
        }
    }

    #[tokio::test]
    async fn push_webhook_rejects_invalid_payload_shapes_and_base64() {
        let state = push_state(PubSubPushAuthenticator::deny_all());

        let invalid_shape = push_webhook(
            AuthorizedPubSubPush,
            State(state.clone()),
            Bytes::from_static(br#"{"unexpected":true}"#),
        )
        .await
        .into_response();
        assert_eq!(invalid_shape.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let invalid_base64_payload = json!({
            "message": {"data": "!!!", "messageId": "m1"},
            "subscription": "projects/test/subscriptions/unknown"
        });
        let invalid_base64 = push_webhook(
            AuthorizedPubSubPush,
            State(state),
            Bytes::from(serde_json::to_vec(&invalid_base64_payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(invalid_base64.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn push_webhook_dispatches_known_lifecycle_events() {
        let state = push_state(PubSubPushAuthenticator::deny_all());
        let event = LifecycleEvent {
            resource_type: "McpServer".to_string(),
            name: "server-1".to_string(),
            ns: "default".to_string(),
            action: 1,
            timestamp: 123,
        };
        let payload = json!({
            "message": {
                "data": general_purpose::STANDARD.encode(event.encode_to_vec()),
                "messageId": "m1"
            },
            "subscription": format!("projects/test/subscriptions/{}", talon::control::topics::RESOURCE_LIFECYCLE_TOPIC)
        });

        let response = push_webhook(
            AuthorizedPubSubPush,
            State(state),
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn push_webhook_surfaces_dispatch_failures_as_internal_errors() {
        let state = push_state(PubSubPushAuthenticator::deny_all());
        let payload = json!({
            "message": {
                "data": general_purpose::STANDARD.encode(b"not-a-protobuf"),
                "messageId": "m1"
            },
            "subscription": format!(
                "projects/test/subscriptions/{}",
                talon::control::topics::SESSION_DISPATCH_TOPIC
            )
        });

        let response = push_webhook(
            AuthorizedPubSubPush,
            State(state),
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn worker_router_with_push_auth_accepts_authenticated_push_requests() {
        let app = worker_router_with_push_auth(
            handler_with_auth(SchedulerRequestAuthenticator::deny_all()),
            Arc::new(PubSubPushAuthenticator::shared_secret(
                "push-secret".to_string(),
            )),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/pubsub/push")
                    .header(header::AUTHORIZATION, "Bearer push-secret")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(r#"{"unexpected":true}"#))
                    .unwrap(),
            )
            .await
            .expect("request should succeed");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn schedule_fire_rejects_unauthorized_and_invalid_payloads() {
        let unauthorized = schedule_fire(
            State(handler_with_auth(SchedulerRequestAuthenticator::deny_all())),
            HeaderMap::new(),
            Bytes::from_static(br#"{"scheduleId":"sched-1"}"#),
        )
        .await
        .into_response();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        let invalid_payload = schedule_fire(
            State(handler_with_auth(
                SchedulerRequestAuthenticator::shared_secret("secret".to_string()),
            )),
            headers,
            Bytes::from_static(br#"not-json"#),
        )
        .await
        .into_response();
        assert_eq!(invalid_payload.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn schedule_fire_accepts_valid_payload_when_no_matching_schedule_exists() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        let payload = json!({
            "namespace": "default",
            "schedule_id": "missing-schedule",
            "revision": 1,
            "intended_run_at": chrono::Utc::now().timestamp_micros()
        });

        let response = schedule_fire(
            State(handler_with_auth(
                SchedulerRequestAuthenticator::shared_secret("secret".to_string()),
            )),
            headers,
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn scheduler_fire_payload_decoder_uses_kind_and_legacy_schedule_shape() {
        let workflow = json!({
            "kind": "workflow",
            "payload": {
                "namespace": "default",
                "workflow": "wf",
                "run_id": "run",
                "step_id": "sleep",
                "attempt": 1,
                "intended_fire_at": 42,
                "reason": "wait"
            }
        });
        match talon::worker::decode_scheduler_fire_payload(&serde_json::to_vec(&workflow).unwrap())
            .unwrap()
        {
            talon::control::scheduling::SchedulerFirePayload::Workflow(payload) => {
                assert_eq!(payload.workflow, "wf");
                assert_eq!(payload.reason, "wait");
            }
            _ => panic!("expected workflow payload"),
        }

        let legacy_schedule = json!({
            "namespace": "default",
            "schedule_id": "nightly",
            "revision": 7,
            "intended_run_at": 123
        });
        match talon::worker::decode_scheduler_fire_payload(
            &serde_json::to_vec(&legacy_schedule).unwrap(),
        )
        .unwrap()
        {
            talon::control::scheduling::SchedulerFirePayload::Schedule(payload) => {
                assert_eq!(payload.schedule_id, "nightly");
                assert_eq!(payload.revision, 7);
            }
            _ => panic!("expected schedule payload"),
        }

        let ambiguous = json!({
            "namespace": "default",
            "workflow": "wf",
            "run_id": "run"
        });
        assert!(talon::worker::decode_scheduler_fire_payload(
            &serde_json::to_vec(&ambiguous).unwrap()
        )
        .is_err());
    }

    #[tokio::test]
    async fn schedule_fire_surfaces_wakeup_processing_failures() {
        let kv = Arc::new(MockKvStore::default());
        kv.set_msg(
            &keys::schedule("default", "nightly"),
            &schedule_with_next_run(4, i64::MAX),
        )
        .await
        .unwrap();

        let handler = WorkerEventHandler {
            cp: Arc::new(ControlPlane::builder(kv, Arc::new(EmptyPubSub)).build()),
            config: Arc::new(Config::default()),
            mcp_registry: Arc::new(McpRegistry::new()),
            scheduler_authenticator: Arc::new(SchedulerRequestAuthenticator::shared_secret(
                "secret".to_string(),
            )),
            worker_id: "test-worker".to_string(),
            fanout_hub: Arc::new(talon::worker::fanout::FanoutHub::new()),
            session_cancellations: Arc::new(
                talon::worker::session_control::SessionCancellationRegistry::default(),
            ),
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        let payload = json!({
            "namespace": "default",
            "schedule_id": "nightly",
            "revision": 4,
            "intended_run_at": i64::MAX
        });

        let response = schedule_fire(
            State(handler),
            headers,
            Bytes::from(serde_json::to_vec(&payload).unwrap()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn serve_worker_http_binds_listener_and_surfaces_address_errors() {
        let handler = handler_with_auth(SchedulerRequestAuthenticator::deny_all());
        let task = tokio::spawn(serve_worker_http(
            handler.clone(),
            "0".to_string(),
            CancellationToken::new(),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        task.abort();
        let err = task.await.expect_err("task should abort");
        assert!(err.is_cancelled());

        let err = serve_worker_http(handler, "not-a-port".to_string(), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid port value"));
    }

    #[tokio::test]
    async fn run_worker_with_routes_pull_mode_and_http_startup() {
        let cp = Arc::new(ControlPlane::noop());
        let config = Arc::new(Config::default());
        let auth = Arc::new(SchedulerRequestAuthenticator::deny_all());
        let spawned = Arc::new(std::sync::Mutex::new(Vec::<(bool, String)>::new()));

        let result = run_worker_with(
            cp,
            config,
            auth,
            |name| match name {
                "PULL_MODE" => Some("1".to_string()),
                "GCP_PROJECT_ID" => Some("project-123".to_string()),
                "PORT" => Some("9099".to_string()),
                _ => None,
            },
            {
                let spawned = spawned.clone();
                move |_handler, pull_mode, project_id, _shutdown_token| {
                    spawned
                        .lock()
                        .expect("spawned lock poisoned")
                        .push((pull_mode, project_id));
                    Vec::new()
                }
            },
            |_handler, port, _shutdown_token| async move {
                assert_eq!(port, "9099");
                Ok(())
            },
            futures::future::pending::<()>(),
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(
            *spawned.lock().expect("spawned lock poisoned"),
            vec![(true, "project-123".to_string())]
        );
    }

    #[tokio::test]
    async fn run_worker_with_surfaces_http_errors_without_pull_mode() {
        let cp = Arc::new(ControlPlane::noop());
        let config = Arc::new(Config::default());
        let auth = Arc::new(SchedulerRequestAuthenticator::deny_all());
        let spawned = Arc::new(std::sync::Mutex::new(Vec::<(bool, String)>::new()));

        let err = run_worker_with(
            cp,
            config,
            auth,
            |_| None,
            {
                let spawned = spawned.clone();
                move |_handler, pull_mode, project_id, _shutdown_token| {
                    spawned
                        .lock()
                        .expect("spawned lock poisoned")
                        .push((pull_mode, project_id));
                    Vec::new()
                }
            },
            |_handler, _port, _shutdown_token| async { anyhow::bail!("serve failed") },
            futures::future::pending::<()>(),
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("serve failed"));
        assert_eq!(
            *spawned.lock().expect("spawned lock poisoned"),
            vec![(false, "talon-local".to_string())]
        );
    }

    #[tokio::test]
    async fn run_worker_with_awaits_http_shutdown_after_signal() {
        let cp = Arc::new(ControlPlane::noop());
        let config = Arc::new(Config::default());
        let auth = Arc::new(SchedulerRequestAuthenticator::deny_all());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let result = run_worker_with(
            cp,
            config,
            auth,
            |_| None,
            |_handler, _pull_mode, _project_id, _shutdown_token| Vec::new(),
            {
                let cancelled = cancelled.clone();
                move |_handler, _port, shutdown_token| {
                    let cancelled = cancelled.clone();
                    async move {
                        shutdown_token.cancelled().await;
                        cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                }
            },
            async move {
                let _ = shutdown_rx.await;
            },
        );

        let signal_task = tokio::spawn(async move {
            let _ = shutdown_tx.send(());
        });

        result.await.unwrap();
        assert!(
            cancelled.load(std::sync::atomic::Ordering::SeqCst),
            "serve future should observe cancellation"
        );
        signal_task.await.unwrap();
    }

    #[tokio::test]
    async fn run_worker_main_with_surfaces_bootstrap_failures() {
        let config_err = run_worker_main_with(
            || anyhow::bail!("config failed"),
            |_| async { Ok(Arc::new(ControlPlane::noop())) },
            |_| async { Ok(Arc::new(SchedulerRequestAuthenticator::deny_all())) },
            |_| None,
            |_handler, _pull_mode, _project_id, _shutdown_token| Vec::new(),
            |_handler, _port, _shutdown_token| async { Ok(()) },
            futures::future::pending::<()>(),
        )
        .await
        .unwrap_err();
        assert!(config_err.to_string().contains("config failed"));

        let _env_lock = talon::test_support::async_env_mutex().lock().await;
        let _private_key = EnvGuard::set(
            platform_jwt::TALON_JWT_PRIVATE_KEY_PEM_ENV,
            TEST_RSA_PRIVATE_KEY,
        );

        let cp_err = run_worker_main_with(
            || Ok(Arc::new(Config::default())),
            |_| async { anyhow::bail!("control plane failed") },
            |_| async { Ok(Arc::new(SchedulerRequestAuthenticator::deny_all())) },
            |_| None,
            |_handler, _pull_mode, _project_id, _shutdown_token| Vec::new(),
            |_handler, _port, _shutdown_token| async { Ok(()) },
            futures::future::pending::<()>(),
        )
        .await
        .unwrap_err();
        assert!(cp_err.to_string().contains("control plane failed"));

        let auth_err = run_worker_main_with(
            || Ok(Arc::new(Config::default())),
            |_| async { Ok(Arc::new(ControlPlane::noop())) },
            |_| async { anyhow::bail!("scheduler auth failed") },
            |_| None,
            |_handler, _pull_mode, _project_id, _shutdown_token| Vec::new(),
            |_handler, _port, _shutdown_token| async { Ok(()) },
            futures::future::pending::<()>(),
        )
        .await
        .unwrap_err();
        assert!(auth_err.to_string().contains("scheduler auth failed"));
    }

    #[tokio::test]
    async fn run_worker_main_with_starts_and_routes_to_worker_runtime() {
        let _env_lock = talon::test_support::async_env_mutex().lock().await;
        let _private_key = EnvGuard::set(
            platform_jwt::TALON_JWT_PRIVATE_KEY_PEM_ENV,
            TEST_RSA_PRIVATE_KEY,
        );
        let spawned = Arc::new(std::sync::Mutex::new(Vec::<(bool, String)>::new()));
        let result = run_worker_main_with(
            || Ok(Arc::new(Config::default())),
            |_| async { Ok(Arc::new(ControlPlane::noop())) },
            |_| async { Ok(Arc::new(SchedulerRequestAuthenticator::deny_all())) },
            |name| match name {
                "PULL_MODE" => Some("1".to_string()),
                "GCP_PROJECT_ID" => Some("project-123".to_string()),
                "PORT" => Some("8181".to_string()),
                _ => None,
            },
            {
                let spawned = spawned.clone();
                move |_handler, pull_mode, project_id, _shutdown_token| {
                    spawned
                        .lock()
                        .expect("spawned lock poisoned")
                        .push((pull_mode, project_id));
                    Vec::new()
                }
            },
            |_handler, port, _shutdown_token| async move {
                assert_eq!(port, "8181");
                Ok(())
            },
            futures::future::pending::<()>(),
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(
            *spawned.lock().expect("spawned lock poisoned"),
            vec![(true, "project-123".to_string())]
        );
    }

    #[tokio::test]
    async fn run_pull_subscription_with_backend_covers_setup_and_receive_failures() {
        let spec = ResolvedPullSubscriptionSpec {
            topic_name: "projects/demo/topics/events".to_string(),
            subscription_name: "projects/demo/subscriptions/events-sub".to_string(),
            event_type: "resource_lifecycle".to_string(),
        };
        let handler = handler_with_auth(SchedulerRequestAuthenticator::deny_all());

        let topic_fail = FakePullBackend {
            fail_topic: true,
            ..Default::default()
        };
        let err = run_pull_subscription_with_backend(
            &topic_fail,
            handler.clone(),
            spec.clone(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to create or inspect PubSub topic"));
        assert_eq!(
            topic_fail
                .calls
                .lock()
                .expect("calls lock poisoned")
                .as_slice(),
            &["topic"]
        );

        let subscription_fail = FakePullBackend {
            fail_subscription: true,
            ..Default::default()
        };
        let err = run_pull_subscription_with_backend(
            &subscription_fail,
            handler.clone(),
            spec.clone(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Failed to create or inspect PubSub subscription"));
        assert_eq!(
            subscription_fail
                .calls
                .lock()
                .expect("calls lock poisoned")
                .as_slice(),
            &["topic", "subscription"]
        );

        let receive_fail = FakePullBackend {
            fail_receive: true,
            ..Default::default()
        };
        let err = run_pull_subscription_with_backend(
            &receive_fail,
            handler.clone(),
            spec.clone(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("PubSub receive loop exited with error"));
        assert_eq!(
            receive_fail
                .calls
                .lock()
                .expect("calls lock poisoned")
                .as_slice(),
            &["topic", "subscription", "receive"]
        );

        let ok = FakePullBackend::default();
        run_pull_subscription_with_backend(
            &ok,
            handler,
            spec,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("successful path should return ok");
        assert_eq!(
            ok.calls.lock().expect("calls lock poisoned").as_slice(),
            &["topic", "subscription", "receive"]
        );
    }

    #[tokio::test]
    async fn run_pull_subscription_loop_retries_after_receive_failure() {
        let handler = handler_with_auth(SchedulerRequestAuthenticator::deny_all());
        let spec = ResolvedPullSubscriptionSpec {
            topic_name: "projects/demo/topics/events".to_string(),
            subscription_name: "projects/demo/subscriptions/events-sub".to_string(),
            event_type: "resource_lifecycle".to_string(),
        };
        let shutdown = CancellationToken::new();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        run_pull_subscription_loop(
            {
                let attempts = attempts.clone();
                let shutdown = shutdown.clone();
                move || {
                    let attempts = attempts.clone();
                    let shutdown = shutdown.clone();
                    async move {
                        let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let backend = if attempt == 0 {
                            FakePullBackend {
                                fail_receive: true,
                                ..Default::default()
                            }
                        } else {
                            FakePullBackend {
                                cancel_on_receive: true,
                                cancel_token: Some(shutdown),
                                ..Default::default()
                            }
                        };
                        Ok::<Box<dyn PullSubscriptionBackend>, anyhow::Error>(Box::new(backend))
                    }
                }
            },
            handler,
            spec,
            shutdown,
        )
        .await;

        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn handle_pull_message_nacks_on_pre_dispatch_cancellation() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let receive_shutdown = CancellationToken::new();
        let dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nacked = Arc::new(std::sync::atomic::AtomicBool::new(false));

        handle_pull_message(
            "resource_lifecycle",
            &shutdown,
            &receive_shutdown,
            {
                let dispatched = dispatched.clone();
                move || {
                    let dispatched = dispatched.clone();
                    async move {
                        dispatched.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok::<(), anyhow::Error>(())
                    }
                }
            },
            {
                let acked = acked.clone();
                move || {
                    let acked = acked.clone();
                    async move {
                        acked.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok::<(), anyhow::Error>(())
                    }
                }
            },
            {
                let nacked = nacked.clone();
                move || {
                    let nacked = nacked.clone();
                    async move {
                        nacked.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok::<(), anyhow::Error>(())
                    }
                }
            },
        )
        .await;

        assert!(!dispatched.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!acked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(nacked.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_pull_message_finishes_inflight_dispatch_after_shutdown() {
        let shutdown = CancellationToken::new();
        let receive_shutdown = CancellationToken::new();
        let dispatch_started = Arc::new(tokio::sync::Notify::new());
        let release_dispatch = Arc::new(tokio::sync::Notify::new());
        let dispatched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let acked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nacked = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let task = tokio::spawn({
            let shutdown = shutdown.clone();
            let receive_shutdown = receive_shutdown.clone();
            let dispatch_started = dispatch_started.clone();
            let release_dispatch = release_dispatch.clone();
            let dispatched = dispatched.clone();
            let acked = acked.clone();
            let nacked = nacked.clone();
            async move {
                handle_pull_message(
                    "resource_lifecycle",
                    &shutdown,
                    &receive_shutdown,
                    move || {
                        let dispatch_started = dispatch_started.clone();
                        let release_dispatch = release_dispatch.clone();
                        let dispatched = dispatched.clone();
                        async move {
                            dispatch_started.notify_one();
                            release_dispatch.notified().await;
                            dispatched.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok::<(), anyhow::Error>(())
                        }
                    },
                    move || {
                        let acked = acked.clone();
                        async move {
                            acked.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok::<(), anyhow::Error>(())
                        }
                    },
                    move || {
                        let nacked = nacked.clone();
                        async move {
                            nacked.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok::<(), anyhow::Error>(())
                        }
                    },
                )
                .await;
            }
        });

        dispatch_started.notified().await;
        shutdown.cancel();
        release_dispatch.notify_one();
        task.await.unwrap();

        assert!(dispatched.load(std::sync::atomic::Ordering::SeqCst));
        assert!(acked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!nacked.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_worker_with_waits_for_pull_tasks_on_shutdown() {
        let cp = Arc::new(ControlPlane::noop());
        let config = Arc::new(Config::default());
        let auth = Arc::new(SchedulerRequestAuthenticator::deny_all());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let pull_task_cleaned_up = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let result = run_worker_with(
            cp,
            config,
            auth,
            |_| None,
            {
                let pull_task_cleaned_up = pull_task_cleaned_up.clone();
                move |_handler, _pull_mode, _project_id, shutdown_token| {
                    let pull_task_cleaned_up = pull_task_cleaned_up.clone();
                    vec![tokio::spawn(async move {
                        shutdown_token.cancelled().await;
                        pull_task_cleaned_up.store(true, std::sync::atomic::Ordering::SeqCst);
                    })]
                }
            },
            |_handler, _port, shutdown_token| async move {
                shutdown_token.cancelled().await;
                Ok(())
            },
            async move {
                let _ = shutdown_rx.await;
            },
        );

        let signal_task = tokio::spawn(async move {
            let _ = shutdown_tx.send(());
        });

        result.await.unwrap();
        signal_task.await.unwrap();
        assert!(
            pull_task_cleaned_up.load(std::sync::atomic::Ordering::SeqCst),
            "background pull tasks should finish before shutdown returns"
        );
    }
}

#[cfg(feature = "aws")]
use talon::contracts::pubsub::TALON_TOPIC_ATTRIBUTE;
