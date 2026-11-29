mod llm_token;
mod websocket;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
pub use cloud_api_types::*;
use futures::AsyncReadExt as _;
use http_client::http::request;
use http_client::{
    AsyncBody, HttpClientWithUrl, HttpRequestExt, Json, Method, Request, Response, StatusCode, Url,
};
use parking_lot::RwLock;
use serde::{Deserialize, de::DeserializeOwned};
use thiserror::Error;

pub use llm_token::LlmApiToken;

const SYNCED_SETTINGS_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct Credentials {
    user_id: u32,
    access_token: String,
}

#[derive(Clone, Copy)]
enum Authentication {
    Credentials,
    Session,
}

#[derive(Debug, Error)]
pub enum ClientApiError {
    /// 401 — credentials are invalid or expired.
    #[error("Unauthorized")]
    Unauthorized,
    /// No credentials have been set on the client.
    #[error("not signed in")]
    NotSignedIn,
    /// Connection-level failure: DNS, TCP, TLS, timeout, etc.
    /// The HTTP request never received a response.
    #[error("connection to {host} failed")]
    ConnectionFailed {
        host: String,
        #[source]
        source: anyhow::Error,
    },
    /// Server returned a non-success HTTP status (other than 401).
    #[error("{host} returned {status}")]
    ServerError {
        host: String,
        status: StatusCode,
        body: String,
    },
    /// Failed to read or parse the response body after a successful HTTP status.
    #[error("invalid response")]
    InvalidResponse(#[source] anyhow::Error),
    /// Failed to build the HTTP request (URL construction, serialization, etc.).
    /// This typically indicates a programming error.
    #[error("failed to build request")]
    RequestBuildFailed(#[source] anyhow::Error),
}

pub struct CloudApiClient {
    credentials: RwLock<Option<Credentials>>,
    http_client: Arc<HttpClientWithUrl>,
    authentication: Authentication,
}

#[derive(Debug, PartialEq)]
pub enum UpdateSyncedSettingsResult {
    Written(UpdateSyncedSettingsResponse),
    Conflict,
    GroupChanged,
    HostNotRegistered,
    Busy,
}

impl CloudApiClient {
    pub fn new(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self {
            credentials: RwLock::new(None),
            http_client,
            authentication: Authentication::Credentials,
        }
    }

    pub fn new_with_session_authentication(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self {
            credentials: RwLock::new(None),
            http_client,
            authentication: Authentication::Session,
        }
    }

    pub fn has_credentials(&self) -> bool {
        self.credentials.read().is_some()
    }

    pub fn user_id(&self) -> Option<u32> {
        self.credentials
            .read()
            .as_ref()
            .map(|credentials| credentials.user_id)
    }

    pub fn set_credentials(&self, user_id: u32, access_token: String) {
        *self.credentials.write() = Some(Credentials {
            user_id,
            access_token,
        });
    }

    pub fn clear_credentials(&self) {
        *self.credentials.write() = None;
    }

    pub fn cloud_host(&self) -> String {
        self.http_client
            .build_zed_cloud_url("/")
            .ok()
            .and_then(|url| url.host_str().map(String::from))
            .unwrap_or_else(|| "cloud.zed.dev".into())
    }

    pub async fn get_authenticated_user(
        &self,
        system_id: Option<String>,
    ) -> Result<GetAuthenticatedUserResponse, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::GET)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/users/me")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .when_some(system_id, |builder, system_id| {
                builder.header(ZED_SYSTEM_ID_HEADER_NAME, system_id)
            });

        self.send_authenticated_json_request(request_builder, AsyncBody::default())
            .await
    }

    async fn create_llm_token(
        &self,
        system_id: Option<String>,
        organization_id: OrganizationId,
    ) -> Result<CreateLlmTokenResponse, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::POST)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/llm_tokens")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .when_some(system_id, |builder, system_id| {
                builder.header(ZED_SYSTEM_ID_HEADER_NAME, system_id)
            });

        self.send_authenticated_json_request(
            request_builder,
            Json(CreateLlmTokenBody { organization_id }),
        )
        .await
    }

    pub async fn update_system_settings(
        &self,
        system_id: String,
        body: UpdateSystemSettingsBody,
    ) -> Result<SystemSettings, ClientApiError> {
        let request_builder = Request::builder()
            .method(Method::PATCH)
            .uri(
                self.http_client
                    .build_zed_cloud_url("/client/system_settings")
                    .map_err(ClientApiError::RequestBuildFailed)?
                    .as_ref(),
            )
            .header(ZED_SYSTEM_ID_HEADER_NAME, system_id);

        self.send_authenticated_json_request(request_builder, Json(body))
            .await
    }

    pub async fn send_authenticated_json_request<T: DeserializeOwned>(
        &self,
        request_builder: request::Builder,
        body: impl Into<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let mut response = self
            .send_authenticated_request(request_builder, body, None)
            .await?;
        Self::read_response_json(&mut response).await
    }

    async fn send_authenticated_request(
        &self,
        request_builder: request::Builder,
        body: impl Into<AsyncBody>,
        expected_user_id: Option<u32>,
    ) -> Result<Response<AsyncBody>, ClientApiError> {
        let request = if matches!(self.authentication, Authentication::Session) {
            build_request(request_builder, body, None)
                .map_err(ClientApiError::RequestBuildFailed)?
        } else {
            let credentials = self.credentials.read();
            let credentials = credentials
                .as_ref()
                .filter(|credentials| {
                    expected_user_id.is_none_or(|user_id| user_id == credentials.user_id)
                })
                .ok_or(ClientApiError::NotSignedIn)?;
            build_request(request_builder, body, Some(credentials))
                .map_err(ClientApiError::RequestBuildFailed)?
        };

        let host = self.cloud_host();
        let mut response = self.http_client.send(request).await.map_err(|source| {
            ClientApiError::ConnectionFailed {
                host: host.clone(),
                source,
            }
        })?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        if status == StatusCode::UNAUTHORIZED {
            return Err(ClientApiError::Unauthorized);
        }

        let body = match Self::read_response_body(&mut response).await {
            Ok(body) => body,
            Err(error) => format!("failed to read response body: {error}"),
        };
        Err(ClientApiError::ServerError { host, status, body })
    }

    async fn read_response_json<T: DeserializeOwned>(
        response: &mut Response<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let body = Self::read_response_body(response).await?;
        serde_json::from_str(&body).map_err(|error| ClientApiError::InvalidResponse(error.into()))
    }

    async fn read_response_body(
        response: &mut Response<AsyncBody>,
    ) -> Result<String, ClientApiError> {
        let mut body = String::new();
        response
            .body_mut()
            .read_to_string(&mut body)
            .await
            .map_err(|error| ClientApiError::InvalidResponse(error.into()))?;
        Ok(body)
    }

    pub async fn validate_credentials(&self, user_id: u32, access_token: &str) -> Result<bool> {
        let request = build_request(
            Request::builder().method(Method::GET).uri(
                self.http_client
                    .build_zed_cloud_url("/client/users/me")?
                    .as_ref(),
            ),
            AsyncBody::default(),
            Some(&Credentials {
                user_id,
                access_token: access_token.into(),
            }),
        )?;

        let mut response = self.http_client.send(request).await?;

        if response.status().is_success() {
            Ok(true)
        } else {
            let mut body = String::new();
            response.body_mut().read_to_string(&mut body).await?;
            if response.status() == StatusCode::UNAUTHORIZED {
                Ok(false)
            } else {
                Err(anyhow!(
                    "Failed to get authenticated user.\nStatus: {:?}\nBody: {body}",
                    response.status()
                ))
            }
        }
    }

    pub async fn get_synced_settings(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        kind: &str,
        check_version: Option<u64>,
    ) -> Result<GetSyncedSettingsResponse, ClientApiError> {
        let mut query = Vec::from([("kind", kind.to_string())]);
        if let Some(check_version) = check_version {
            query.push(("check_version", check_version.to_string()));
        }
        let url = self
            .http_client
            .build_zed_cloud_url_with_query("/client/synced_settings", query)
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_json_request(
            Method::GET,
            url,
            expected_user_id,
            system_id,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn update_synced_settings(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResult, ClientApiError> {
        let url = self
            .http_client
            .build_zed_cloud_url("/client/synced_settings")
            .map_err(ClientApiError::RequestBuildFailed)?;
        match self
            .send_synced_settings_json_request(
                Method::PUT,
                url,
                expected_user_id,
                system_id,
                Json(body),
            )
            .await
        {
            Ok(response) => Ok(UpdateSyncedSettingsResult::Written(response)),
            Err(ClientApiError::ServerError { status, body, .. })
                if status == StatusCode::CONFLICT =>
            {
                if server_error_code(&body).as_deref() == Some("settings_sync_group_changed") {
                    Ok(UpdateSyncedSettingsResult::GroupChanged)
                } else {
                    Ok(UpdateSyncedSettingsResult::Conflict)
                }
            }
            Err(ClientApiError::ServerError { status, .. })
                if status == StatusCode::PRECONDITION_FAILED =>
            {
                Ok(UpdateSyncedSettingsResult::HostNotRegistered)
            }
            Err(ClientApiError::ServerError { status, .. }) if status == StatusCode::LOCKED => {
                Ok(UpdateSyncedSettingsResult::Busy)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn list_synced_settings_hosts(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
    ) -> Result<ListSyncedSettingsHostsResponse, ClientApiError> {
        let url = self
            .http_client
            .build_zed_cloud_url("/client/synced_settings/hosts")
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_json_request(
            Method::GET,
            url,
            expected_user_id,
            system_id,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn join_synced_settings_group(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<SyncedSettingsHost, ClientApiError> {
        let url = self
            .http_client
            .build_zed_cloud_url("/client/synced_settings/hosts/current")
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_json_request(
            Method::PUT,
            url,
            expected_user_id,
            system_id,
            Json(body),
        )
        .await
    }

    pub async fn update_synced_settings_host(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        host_system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<SyncedSettingsHost, ClientApiError> {
        let url = self.synced_settings_host_url(host_system_id)?;
        self.send_synced_settings_json_request(
            Method::PATCH,
            url,
            expected_user_id,
            system_id,
            Json(body),
        )
        .await
    }

    pub async fn delete_synced_settings_host(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        host_system_id: &str,
        expected_device_id: &str,
        expected_current_group_id: &str,
    ) -> Result<(), ClientApiError> {
        let mut url = self.synced_settings_host_url(host_system_id)?;
        url.query_pairs_mut()
            .append_pair("expected_device_id", expected_device_id)
            .append_pair("expected_current_group_id", expected_current_group_id);
        self.send_synced_settings_request(Method::DELETE, url, expected_user_id, system_id)
            .await
    }

    pub async fn list_synced_settings_history(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        kind: &str,
        limit: u32,
    ) -> Result<ListSyncedSettingsHistoryResponse, ClientApiError> {
        let url = self
            .http_client
            .build_zed_cloud_url_with_query(
                "/client/synced_settings/history",
                [("kind", kind.to_string()), ("limit", limit.to_string())],
            )
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_json_request(
            Method::GET,
            url,
            expected_user_id,
            system_id,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn get_synced_settings_revision(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse, ClientApiError> {
        let path = format!("/client/synced_settings/history/{version}");
        let url = self
            .http_client
            .build_zed_cloud_url_with_query(&path, [("kind", kind)])
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_json_request(
            Method::GET,
            url,
            expected_user_id,
            system_id,
            AsyncBody::default(),
        )
        .await
    }

    pub async fn erase_synced_settings(
        &self,
        expected_user_id: u32,
        system_id: Option<String>,
        scope: SyncedSettingsErasureScope,
        expected_group_id: Option<&str>,
        expected_device_id: Option<&str>,
    ) -> Result<(), ClientApiError> {
        let scope_name = match scope {
            SyncedSettingsErasureScope::Group => "group",
            SyncedSettingsErasureScope::Account => "account",
        };
        let mut query = Vec::from([("scope", String::from(scope_name))]);
        if scope == SyncedSettingsErasureScope::Group {
            if let Some(group_id) = expected_group_id {
                query.push(("group_id", String::from(group_id)));
            }
            if let Some(device_id) = expected_device_id {
                query.push(("expected_device_id", String::from(device_id)));
            }
        }
        let url = self
            .http_client
            .build_zed_cloud_url_with_query("/client/synced_settings", query)
            .map_err(ClientApiError::RequestBuildFailed)?;
        self.send_synced_settings_request(Method::DELETE, url, expected_user_id, system_id)
            .await
    }

    fn synced_settings_host_url(&self, host_system_id: &str) -> Result<Url, ClientApiError> {
        if host_system_id.is_empty() || host_system_id == "." || host_system_id == ".." {
            return Err(ClientApiError::RequestBuildFailed(anyhow!(
                "invalid host system ID: {host_system_id:?}"
            )));
        }
        let mut url = self
            .http_client
            .build_zed_cloud_url("/client/synced_settings/hosts")
            .map_err(ClientApiError::RequestBuildFailed)?;
        url.path_segments_mut()
            .map_err(|()| {
                ClientApiError::RequestBuildFailed(anyhow!("Zed Cloud URL cannot be a base"))
            })?
            .push(host_system_id);
        Ok(url)
    }

    async fn send_synced_settings_json_request<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        expected_user_id: u32,
        system_id: Option<String>,
        body: impl Into<AsyncBody>,
    ) -> Result<T, ClientApiError> {
        let mut response = self
            .send_authenticated_request(
                synced_settings_request(method, &url, system_id),
                body,
                Some(expected_user_id),
            )
            .await?;
        Self::read_response_json(&mut response).await
    }

    async fn send_synced_settings_request(
        &self,
        method: Method,
        url: Url,
        expected_user_id: u32,
        system_id: Option<String>,
    ) -> Result<(), ClientApiError> {
        let status = self
            .send_authenticated_request(
                synced_settings_request(method, &url, system_id),
                AsyncBody::default(),
                Some(expected_user_id),
            )
            .await?
            .status();
        if status == StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(ClientApiError::InvalidResponse(anyhow!(
                "expected 204 No Content, got {status}"
            )))
        }
    }

    pub async fn submit_agent_feedback(&self, body: SubmitAgentThreadFeedbackBody) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/agent_thread")?
                .as_ref(),
        );

        self.send_authenticated_request(
            request,
            AsyncBody::from(serde_json::to_string(&body)?),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn submit_agent_feedback_comments(
        &self,
        body: SubmitAgentThreadFeedbackCommentsBody,
    ) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/agent_thread_comments")?
                .as_ref(),
        );

        self.send_authenticated_request(
            request,
            AsyncBody::from(serde_json::to_string(&body)?),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn submit_edit_prediction_feedback(
        &self,
        body: SubmitEditPredictionFeedbackBody,
    ) -> Result<()> {
        let request = Request::builder().method(Method::POST).uri(
            self.http_client
                .build_zed_cloud_url("/client/feedback/edit_prediction")?
                .as_ref(),
        );

        self.send_authenticated_request(
            request,
            AsyncBody::from(serde_json::to_string(&body)?),
            None,
        )
        .await?;
        Ok(())
    }
}

fn build_request(
    req: request::Builder,
    body: impl Into<AsyncBody>,
    credentials: Option<&Credentials>,
) -> Result<Request<AsyncBody>> {
    Ok(req
        .header("Content-Type", "application/json")
        .when_some(credentials, |request, credentials| {
            request.header(
                "Authorization",
                format!("{} {}", credentials.user_id, credentials.access_token),
            )
        })
        .body(body.into())?)
}

fn synced_settings_request(
    method: Method,
    url: &Url,
    system_id: Option<String>,
) -> request::Builder {
    Request::builder()
        .method(method)
        .uri(url.as_ref())
        .timeout(SYNCED_SETTINGS_REQUEST_TIMEOUT)
        .when_some(system_id, |builder, system_id| {
            builder.header(ZED_SYSTEM_ID_HEADER_NAME, system_id)
        })
}

#[derive(Deserialize)]
struct ServerErrorCode {
    code: Option<String>,
}

fn server_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<ServerErrorCode>(body)
        .ok()
        .and_then(|response| response.code)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http_client::FakeHttpClient;

    use super::*;

    #[test]
    fn build_session_authenticated_request_without_authorization_header() -> Result<()> {
        let request = build_request(
            Request::builder().uri("https://cloud.zed.dev/client/users/me"),
            AsyncBody::default(),
            None,
        )?;

        assert_eq!(
            request
                .headers()
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert!(!request.headers().contains_key("Authorization"));
        Ok(())
    }

    #[test]
    fn build_credentials_authenticated_request_with_authorization_header() -> Result<()> {
        let request = build_request(
            Request::builder().uri("https://cloud.zed.dev/client/users/me"),
            AsyncBody::default(),
            Some(&Credentials {
                user_id: 123,
                access_token: "token".into(),
            }),
        )?;

        assert_eq!(
            request
                .headers()
                .get("Authorization")
                .and_then(|value| value.to_str().ok()),
            Some("123 token")
        );
        Ok(())
    }

    #[test]
    fn update_synced_settings_maps_refusals_serializes_device_id_and_checks_account() {
        let request_count = Arc::new(AtomicUsize::new(0));
        let recorded_bodies = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let client = CloudApiClient::new(FakeHttpClient::create({
            let request_count = request_count.clone();
            let recorded_bodies = recorded_bodies.clone();
            move |request| {
                let recorded_bodies = recorded_bodies.clone();
                let step = request_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    let mut body_text = String::new();
                    request.into_body().read_to_string(&mut body_text).await?;
                    recorded_bodies.lock().push(body_text);
                    let (status, body) = match step {
                        0 => (
                            StatusCode::CONFLICT,
                            r#"{"code":"settings_sync_group_changed","message":"moved","url":null}"#,
                        ),
                        1 => (
                            StatusCode::CONFLICT,
                            r#"{"code":"settings_sync_conflict","message":"conflict","url":null}"#,
                        ),
                        2 => (StatusCode::CONFLICT, "Conflict"),
                        3 => (StatusCode::PRECONDITION_FAILED, ""),
                        _ => (StatusCode::LOCKED, ""),
                    };
                    Ok(Response::builder()
                        .status(status)
                        .body(AsyncBody::from(body))?)
                }
            }
        }));
        client.set_credentials(1, "token".to_string());
        let update = |expected_user_id| {
            futures::executor::block_on(client.update_synced_settings(
                expected_user_id,
                None,
                UpdateSyncedSettingsBody {
                    kind: SYNCED_SETTINGS_KIND_SETTINGS.to_string(),
                    base_version: Some(1),
                    schema_epoch: 1,
                    doc: serde_json::json!({}),
                    expected_group_id: String::from("home"),
                    expected_device_id: String::from("device-1"),
                    exclusions: Vec::new(),
                    operation_id: String::from("00000000-0000-4000-8000-000000000001"),
                },
            ))
            .map_err(|error| error.to_string())
        };

        assert_eq!(
            (
                update(1),
                update(1),
                update(1),
                update(1),
                update(1),
                update(2),
                request_count.load(Ordering::SeqCst),
            ),
            (
                Ok(UpdateSyncedSettingsResult::GroupChanged),
                Ok(UpdateSyncedSettingsResult::Conflict),
                Ok(UpdateSyncedSettingsResult::Conflict),
                Ok(UpdateSyncedSettingsResult::HostNotRegistered),
                Ok(UpdateSyncedSettingsResult::Busy),
                Err(String::from("not signed in")),
                5,
            )
        );
        let parsed = serde_json::from_str::<serde_json::Value>(&recorded_bodies.lock()[0]).unwrap();
        assert_eq!(
            parsed.get("expected_device_id"),
            Some(&serde_json::json!("device-1"))
        );

        let decoded = serde_json::from_str::<GetSyncedSettingsResponse>(
            r#"{"group_id":"home","device_id":"device-1","synced_settings":null}"#,
        )
        .unwrap();
        assert_eq!(decoded.device_id.as_deref(), Some("device-1"));
    }

    #[test]
    fn erase_and_delete_host_validate_status_account_and_url_encoding() {
        let recorded_requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let request_count = Arc::new(AtomicUsize::new(0));
        let client = CloudApiClient::new(FakeHttpClient::create({
            let recorded_requests = recorded_requests.clone();
            move |request| {
                recorded_requests
                    .lock()
                    .push((request.method().clone(), request.uri().to_string()));
                let status = if request_count
                    .fetch_add(1, Ordering::SeqCst)
                    .is_multiple_of(2)
                {
                    StatusCode::OK
                } else {
                    StatusCode::NO_CONTENT
                };
                async move {
                    Ok(Response::builder()
                        .status(status)
                        .body(AsyncBody::default())?)
                }
            }
        }));
        client.set_credentials(1, "token".to_string());

        let erase = |expected_user_id, scope, group_id, device_id| {
            futures::executor::block_on(client.erase_synced_settings(
                expected_user_id,
                None,
                scope,
                group_id,
                device_id,
            ))
            .map_err(|error| error.to_string())
        };
        assert_eq!(
            (
                erase(
                    1,
                    SyncedSettingsErasureScope::Account,
                    Some("ignored-group"),
                    Some("ignored-device"),
                ),
                erase(
                    1,
                    SyncedSettingsErasureScope::Group,
                    Some("group/1=2"),
                    Some("dev id&1"),
                ),
                erase(2, SyncedSettingsErasureScope::Account, None, None),
            ),
            (
                Err(String::from("invalid response")),
                Ok(()),
                Err(String::from("not signed in")),
            )
        );
        assert_eq!(
            recorded_requests.lock()[..2],
            [
                (
                    Method::DELETE,
                    String::from("http://test.example/client/synced_settings?scope=account"),
                ),
                (
                    Method::DELETE,
                    String::from(
                        "http://test.example/client/synced_settings?scope=group&group_id=group%2F1%3D2&expected_device_id=dev+id%261",
                    ),
                ),
            ]
        );

        for invalid_host_id in ["", ".", ".."] {
            assert!(matches!(
                client.synced_settings_host_url(invalid_host_id),
                Err(ClientApiError::RequestBuildFailed(_))
            ));
        }

        let delete = |expected_user_id| {
            futures::executor::block_on(client.delete_synced_settings_host(
                expected_user_id,
                Some(String::from("sys-caller")),
                "host/1?a=b%25",
                "dev id&1",
                "group/1=2",
            ))
            .map_err(|error| error.to_string())
        };
        assert_eq!(
            (delete(1), delete(1), delete(2)),
            (
                Err(String::from("invalid response")),
                Ok(()),
                Err(String::from("not signed in")),
            )
        );
        let expected_delete_uri = String::from(
            "http://test.example/client/synced_settings/hosts/host%2F1%3Fa=b%2525?expected_device_id=dev+id%261&expected_current_group_id=group%2F1%3D2",
        );
        assert_eq!(
            recorded_requests.lock()[2..],
            [
                (Method::DELETE, expected_delete_uri.clone()),
                (Method::DELETE, expected_delete_uri),
            ]
        );
    }
}
