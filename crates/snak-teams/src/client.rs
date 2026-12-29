// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Endpoints derived from Squads (https://github.com/IanTerzo/Squads, src/api.rs, MPL-2.0).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::auth::{self, AccessToken, scope};
use crate::error::{CoreError, Result};
use crate::models::{ChannelPage, Me, MessagePage, Person, UserDetails};
use crate::store::StoredLogin;

const TEAMS: &str = "https://teams.microsoft.com";
const GRAPH_BATCH_LIMIT: usize = 20;
// Skype tokens share the access token cache; this key can never collide with a scope URL.
const SKYPE_TOKEN_KEY: &str = "skypetoken";
#[cfg(all(test, feature = "calls"))]
pub(crate) const TEST_BEARER_TOKEN: &str = "test-bearer-token";
#[cfg(all(test, feature = "calls"))]
pub(crate) const TEST_SKYPE_TOKEN: &str = "test-skype-token";

pub struct SearchHit {
    pub conversation_id: String,
    pub message_id: String,
    pub author: String,
    pub sent_at: Option<String>,
    pub snippet: String,
}

pub struct TeamsClient {
    http: reqwest::Client,
    refresh_token: Mutex<String>,
    tokens: Mutex<HashMap<&'static str, AccessToken>>,
    region: String,
    /// The tenant's partition from authz; empty when authz named none.
    partition: String,
    me: Me,
    /// Sign-out epoch this client started under; see `store::epoch`.
    store_epoch: u64,
    calendar: std::sync::Mutex<CalendarRoutes>,
    /// What the push loop replies to Teams' acceptance of a placed call.
    pub(crate) acceptance_reply: std::sync::Arc<crate::trouter::AcceptanceReply>,
}

impl TeamsClient {
    /// Builds a client from a stored refresh token: finds the tenant's region and the signed-in user.
    pub async fn connect(http: reqwest::Client, login: StoredLogin) -> Result<Self> {
        let mut client = Self {
            http,
            refresh_token: Mutex::new(login.token),
            tokens: Mutex::new(HashMap::new()),
            region: String::new(),
            partition: String::new(),
            store_epoch: login.epoch,
            calendar: Default::default(),
            acceptance_reply: Default::default(),
            me: Me {
                id: String::new(),
                display_name: None,
                mail: None,
                user_principal_name: None,
            },
        };
        (client.region, client.partition) = client.discover_region().await?;
        tracing::debug!(
            partition = !client.partition.is_empty(),
            "authz: whether it named a partition"
        );
        client.me = client
            .get_json(scope::GRAPH, "https://graph.microsoft.com/v1.0/me")
            .await?;
        Ok(client)
    }

    /// A signed-in client for tests: fixed tokens that never expire within a
    /// test, so nothing reaches the token endpoint or the Keychain.
    #[cfg(all(test, feature = "calls"))]
    pub(crate) fn signed_in_for_tests(id: &str, display_name: &str) -> Self {
        let token = |value: &str| AccessToken {
            value: value.to_string(),
            expires_at: Instant::now() + Duration::from_secs(3600),
        };
        let tokens = HashMap::from([
            (scope::CHAT, token(TEST_BEARER_TOKEN)),
            (SKYPE_TOKEN_KEY, token(TEST_SKYPE_TOKEN)),
        ]);
        Self {
            http: reqwest::Client::new(),
            refresh_token: Mutex::new(String::new()),
            tokens: Mutex::new(tokens),
            region: "emea".into(),
            partition: "test01".into(),
            me: Me {
                id: id.to_string(),
                display_name: Some(display_name.to_string()),
                mail: None,
                user_principal_name: None,
            },
            store_epoch: 0,
            calendar: Default::default(),
            acceptance_reply: Default::default(),
        }
    }

    /// This client as if authz had named no partition.
    #[cfg(all(test, feature = "calls"))]
    pub(crate) fn without_partition(mut self) -> Self {
        self.partition.clear();
        self
    }

    pub fn me(&self) -> &Me {
        &self.me
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// The tenant's partition, which the web client sends with every call
    /// request; `None` when authz named none.
    pub fn partition(&self) -> Option<&str> {
        Some(self.partition.as_str()).filter(|p| !p.is_empty())
    }

    pub(crate) async fn token(&self, scope: &'static str) -> Result<String> {
        if let Some(token) = self.tokens.lock().await.get(scope)
            && token.expires_at > Instant::now()
        {
            return Ok(token.value.clone());
        }

        let mut refresh = self.refresh_token.lock().await;
        // Someone may have refreshed this scope while we waited for the lock.
        if let Some(token) = self.tokens.lock().await.get(scope)
            && token.expires_at > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let (token, rotated) = auth::access_token(&self.http, &refresh, scope)
            .await
            .inspect_err(|e| tracing::warn!(scope, error = %e, "token refresh failed"))?;
        tracing::debug!(scope, "access token refreshed");
        if let Some(rotated) = rotated {
            // The new access token is good either way; a failed save (say, a
            // denied Keychain prompt) only means the next launch uses an older,
            // still valid refresh token.
            if let Err(e) = crate::store::save(rotated.clone(), false, self.store_epoch).await {
                tracing::warn!(error = %e, "could not save the rotated refresh token");
            }
            *refresh = rotated;
        }
        let value = token.value.clone();
        self.tokens.lock().await.insert(scope, token);
        Ok(value)
    }

    /// Skype token for services that predate Entra auth (Trouter, the registrar).
    /// Derived from Squads (src/api.rs, `gen_skype_token`).
    pub(crate) async fn skype_token(&self) -> Result<String> {
        if let Some(token) = self.tokens.lock().await.get(SKYPE_TOKEN_KEY)
            && token.expires_at > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let (body, url) = self.authz().await?;
        self.cache_skype_token(&body)
            .await
            .ok_or(CoreError::MissingField {
                url,
                field: "tokens.skypeToken",
            })
    }

    /// Drops a cached Skype token the server has rejected before its expiry.
    pub(crate) async fn forget_skype_token(&self) {
        self.tokens.lock().await.remove(SKYPE_TOKEN_KEY);
    }

    /// Drops the Skype token only if it is still the one that was rejected,
    /// so parallel 401s don't each throw away a token another just fetched.
    pub(crate) async fn forget_skype_token_if(&self, rejected: &str) {
        let mut tokens = self.tokens.lock().await;
        if tokens
            .get(SKYPE_TOKEN_KEY)
            .is_some_and(|t| t.value == rejected)
        {
            tokens.remove(SKYPE_TOKEN_KEY);
        }
    }

    /// Drops a cached access token for `scope` the server has rejected,
    /// unless a parallel request already replaced it.
    #[cfg(feature = "calls")]
    pub(crate) async fn forget_token(&self, scope: &'static str, rejected: &str) {
        let mut tokens = self.tokens.lock().await;
        if tokens.get(scope).is_some_and(|t| t.value == rejected) {
            tokens.remove(scope);
        }
    }

    /// The tenant's service map from authz, where the calling URLs live.
    #[cfg(feature = "calls")]
    pub(crate) async fn region_gtms(&self) -> Result<Value> {
        let (body, url) = self.authz().await?;
        self.cache_skype_token(&body).await;
        body.get("regionGtms")
            .cloned()
            .ok_or(CoreError::MissingField {
                url,
                field: "regionGtms",
            })
    }

    // The same authz response carries both the region and a Skype token, so
    // one call at connect time fills both.
    async fn authz(&self) -> Result<(Value, String)> {
        let url = format!("{TEAMS}/api/authsvc/v1.0/authz");
        let body = self
            .call(scope::SKYPE, &url, |http, token| {
                http.post(&url)
                    .bearer_auth(token)
                    .header("Content-Length", "0")
            })
            .await?;
        Ok((body, url))
    }

    async fn cache_skype_token(&self, authz: &Value) -> Option<String> {
        let tokens = authz.get("tokens")?;
        let value = tokens.get("skypeToken")?.as_str()?.to_string();
        let lifetime = auth::expires_in_secs(tokens.get("expiresIn")).saturating_sub(60);
        self.tokens.lock().await.insert(
            SKYPE_TOKEN_KEY,
            AccessToken {
                value: value.clone(),
                expires_at: Instant::now() + Duration::from_secs(lifetime),
            },
        );
        Some(value)
    }

    // Squads hardcodes `emea`. The authz response says which regional chat
    // service this tenant lives on, e.g. https://emea.ng.msg.teams.microsoft.com.
    async fn discover_region(&self) -> Result<(String, String)> {
        let (body, _) = self.authz().await?;
        self.cache_skype_token(&body).await;
        let partition = body
            .get("partition")
            .and_then(Value::as_str)
            .filter(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or_default()
            .to_string();
        if let Some(region) = body.get("region").and_then(Value::as_str) {
            return Ok((region.to_string(), partition));
        }
        let from_chat_service = body
            .pointer("/regionGtms/chatService")
            .and_then(Value::as_str)
            .and_then(|url| url.strip_prefix("https://"))
            .and_then(|host| host.split('.').next())
            .map(str::to_string);
        Ok((
            from_chat_service.unwrap_or_else(|| "emea".to_string()),
            partition,
        ))
    }

    async fn get_json<T: DeserializeOwned>(&self, scope: &'static str, url: &str) -> Result<T> {
        self.call(scope, url, |http, token| http.get(url).bearer_auth(token))
            .await
    }

    /// Sends with a token for `scope`. A 401 means the token was revoked or
    /// its claims changed (we advertise CP1, so Entra may issue long-lived
    /// tokens and revoke them mid-life): drop it and retry once with a new one.
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        scope: &'static str,
        url: &str,
        build: impl Fn(&reqwest::Client, String) -> reqwest::RequestBuilder,
    ) -> Result<T> {
        let res = self.call_response(scope, build).await?;
        decode(res, url).await
    }

    /// [`Self::call`] without decoding, for callers that need the headers.
    async fn call_response(
        &self,
        scope: &'static str,
        build: impl Fn(&reqwest::Client, String) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let token = self.token(scope).await?;
        let res = send_throttled(|| build(&self.http, token.clone())).await?;
        if res.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(res);
        }
        tracing::info!(scope, "access token rejected; getting a new one");
        {
            // Only drop the token that was rejected: if a parallel request
            // already replaced it, removing that one would refresh again.
            let mut tokens = self.tokens.lock().await;
            if tokens.get(scope).is_some_and(|t| t.value == token) {
                tokens.remove(scope);
            }
        }
        let token = self.token(scope).await?;
        send_throttled(|| build(&self.http, token.clone())).await
    }

    /// All joined teams with their channels, plus all chats.
    pub async fn teams_and_chats(&self) -> Result<UserDetails> {
        let url = format!(
            "{TEAMS}/api/csa/{}/api/v2/teams/users/me?isPrefetch=false&enableMembershipSummary=true&enableRC2Fetch=false",
            self.region
        );
        self.get_json(scope::CHAT_AGGREGATOR, &url).await
    }

    /// The user's calendar between `start` and `end`, the way the Teams web
    /// client loads it. Some tenants only answer the classic route, so a
    /// refusal of one tries the other, and the one that answered is asked
    /// first from then on.
    pub async fn calendar_view(
        &self,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> Result<Value> {
        const QUERY_TIME: &str = "%Y-%m-%dT%H:%M:%SZ";
        let (start, end) = (start.format(QUERY_TIME), end.format(QUERY_TIME));
        let current = format!(
            "{TEAMS}/api/mt/{}/v2.1/me/calendars/calendarView?startDate={start}&endDate={end}",
            self.region
        );
        let classic = format!(
            "{TEAMS}/api/mt/{}/beta/me/calendarEvents?StartDate={start}&EndDate={end}",
            self.region
        );
        let prefer_classic = {
            let routes = self.calendar_routes();
            if routes.resting(Instant::now()) {
                return Err(CoreError::CalendarResting);
            }
            routes.classic_first
        };
        let (first, second) = if prefer_classic {
            (&classic, &current)
        } else {
            (&current, &classic)
        };
        match self.get_json(scope::SKYPE, first).await {
            Err(e) if is_route_refusal(&e) => match self.get_json(scope::SKYPE, second).await {
                Ok(body) => {
                    self.calendar_routes().answered(!prefer_classic);
                    Ok(body)
                }
                Err(e) => {
                    self.calendar_routes().second_failed(&e, Instant::now());
                    Err(e)
                }
            },
            result => result,
        }
    }

    fn calendar_routes(&self) -> std::sync::MutexGuard<'_, CalendarRoutes> {
        self.calendar.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Raw JSON for diagnosing schema drift in the undocumented endpoints.
    #[doc(hidden)]
    pub async fn raw_teams_and_chats(&self) -> Result<serde_json::Value> {
        let url = format!(
            "{TEAMS}/api/csa/{}/api/v2/teams/users/me?isPrefetch=false&enableMembershipSummary=true&enableRC2Fetch=false",
            self.region
        );
        self.get_json(scope::CHAT_AGGREGATOR, &url).await
    }

    #[doc(hidden)]
    pub async fn raw_channel_posts(
        &self,
        team_id: &str,
        channel_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{TEAMS}/api/csa/{}/api/v2/teams/{}/channels/{}",
            self.region,
            urlencode(team_id),
            urlencode(channel_id)
        );
        self.get_json(scope::CHAT_AGGREGATOR, &url).await
    }

    /// Newest-first page of a chat's messages.
    pub async fn chat_messages(&self, conversation_id: &str) -> Result<MessagePage> {
        self.newest_chat_messages(conversation_id, 200).await
    }

    /// The newest `page_size` messages of a chat, newest first.
    pub async fn newest_chat_messages(
        &self,
        conversation_id: &str,
        page_size: u32,
    ) -> Result<MessagePage> {
        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/messages?pageSize={page_size}",
            self.region,
            urlencode(conversation_id)
        );
        self.get_json(scope::CHAT, &url).await
    }

    /// The page of a chat's messages behind `backward_link`, the link an
    /// earlier [`Self::chat_messages`] or `chat_messages_before` page gave.
    pub async fn chat_messages_before(&self, backward_link: &str) -> Result<MessagePage> {
        // The link comes out of a response body; the bearer token only goes
        // where chat_messages itself would send it.
        let Some(link) = chat_link(backward_link, &self.region) else {
            return Err(CoreError::UntrustedLink);
        };
        self.get_json(scope::CHAT, link.as_str()).await
    }

    /// Recent channel posts, each with its replies, with where the next,
    /// older page keeps going.
    pub async fn channel_posts(&self, team_id: &str, channel_id: &str) -> Result<ChannelPage> {
        let url = format!(
            "{TEAMS}/api/csa/{}/api/v2/teams/{}/channels/{}",
            self.region,
            urlencode(team_id),
            urlencode(channel_id)
        );
        self.get_json(scope::CHAT_AGGREGATOR, &url).await
    }

    /// The channel posts older than `continuation_token`, a cursor from an
    /// earlier [`Self::channel_posts`] or `channel_posts_before` response.
    pub async fn channel_posts_before(
        &self,
        team_id: &str,
        channel_id: &str,
        continuation_token: &str,
    ) -> Result<ChannelPage> {
        let url = format!(
            "{TEAMS}/api/csa/{}/api/v2/teams/{}/channels/{}?continuationToken={}",
            self.region,
            urlencode(team_id),
            urlencode(channel_id),
            urlencode(continuation_token)
        );
        self.get_json(scope::CHAT_AGGREGATOR, &url).await
    }

    /// Bytes of an image embedded in a message. Only Microsoft's own media
    /// hosts get the Skype token: message HTML is written by other people.
    pub async fn image(&self, url: &str) -> Result<Vec<u8>> {
        const MAX_BYTES: usize = 25 * 1024 * 1024;
        let Some((url, host)) = crate::backend::classify_parsed_url(url) else {
            return Err(CoreError::Push(
                "refusing to fetch an image from that host".into(),
            ));
        };
        let request = |token: Option<String>| match token {
            Some(token) => self
                .http
                .get(url.clone())
                .header("Authorization", format!("skype_token {token}")),
            // Public CDN: deliberately no credentials.
            None => self.http.get(url.clone()),
        };
        let token = match host {
            crate::backend::MediaHost::Teams => Some(self.skype_token().await?),
            crate::backend::MediaHost::Giphy => None,
        };
        let mut res = request(token.clone()).send().await?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(rejected) = &token
        {
            self.forget_skype_token_if(rejected).await;
            res = request(Some(self.skype_token().await?)).send().await?;
        }
        let status = res.status();
        if !status.is_success() {
            return Err(CoreError::Http {
                status: status.as_u16(),
                url: url.path().to_string(),
                body: String::default(),
            });
        }
        // Capped while streaming, not after: the server picks the body size.
        if res.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
            return Err(CoreError::Push("image too large".into()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(CoreError::Push("image too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Creates the one-on-one chat with a user by object id and returns its
    /// conversation id. A unique-roster thread is idempotent: when the chat
    /// already exists, Teams hands back the existing one.
    pub async fn create_direct_chat(&self, person_id: &str) -> Result<String> {
        let url = format!("{TEAMS}/api/chatsvc/{}/v1/threads", self.region);
        let body = json!({
            "members": [
                { "id": format!("8:orgid:{}", self.me.id), "role": "Admin" },
                { "id": format!("8:orgid:{person_id}"), "role": "Admin" },
            ],
            "properties": {
                "threadType": "chat",
                "fixedRoster": "true",
                "uniquerosterthread": "true",
            },
        });
        let res = self
            .call_response(scope::CHAT, |http, token| {
                http.post(&url).bearer_auth(token).json(&body)
            })
            .await?;
        let location = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .and_then(thread_id_from_location);
        let _: Value = decode(res, &url).await?;
        location.ok_or(CoreError::MissingField {
            url,
            field: "Location",
        })
    }

    /// A person's profile photo, as raw image bytes. People without a photo
    /// get a 404, which is a person, not a failure.
    pub async fn photo(&self, object_id: &str) -> Result<Option<Vec<u8>>> {
        const MAX_BYTES: usize = 1024 * 1024;
        let url = format!("https://graph.microsoft.com/v1.0/users/{object_id}/photo/$value");
        let mut res = self
            .call_response(scope::GRAPH, |http, token| {
                http.get(&url).bearer_auth(token)
            })
            .await?;
        let status = res.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(CoreError::Http {
                status: status.as_u16(),
                url: url.clone(),
                body: String::default(),
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err(CoreError::Push("photo too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    /// Moves the read marker to now, which clears unread in every Teams client.
    pub async fn mark_read(&self, conversation_id: &str) -> Result<()> {
        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/properties?name=consumptionhorizon",
            self.region,
            urlencode(conversation_id)
        );
        // Squads sends the current time in all three slots (message id;
        // timestamp; client message id) and Teams accepts it.
        let now = chrono::Utc::now().timestamp_millis();
        let body = json!({ "consumptionhorizon": format!("{now};{now};{now}") });
        let _: Value = self
            .call(scope::CHAT, &url, |http, token| {
                http.put(&url).bearer_auth(token).json(&body)
            })
            .await?;
        Ok(())
    }

    /// Sends message HTML to a chat or channel as is: the caller escapes text
    /// and checks links. Pass `reply_to` to reply in a channel thread.
    /// `mentions` is the JSON list of the people the HTML's mention spans name.
    pub async fn send_html(
        &self,
        conversation_id: &str,
        reply_to: Option<&str>,
        html: &str,
        mentions: &str,
    ) -> Result<()> {
        let target = match reply_to {
            Some(root) => format!("{conversation_id};messageid={root}"),
            None => conversation_id.to_string(),
        };
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let client_message_id = chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or_default()
            .to_string();
        let body = json!({
            "id": "-1",
            "type": "Message",
            "conversationid": target,
            "conversationLink": format!("blah/{target}"),
            "from": format!("8:orgid:{}", self.me.id),
            "composetime": now,
            "originalarrivaltime": now,
            "content": html,
            "messagetype": "RichText/Html",
            "contenttype": "Text",
            "imdisplayname": self.me.display_name,
            "clientmessageid": client_message_id,
            "callId": "",
            "state": 0,
            "version": "0",
            "amsreferences": [],
            "properties": {
                "importance": "",
                "subject": null,
                "title": "",
                "cards": "[]",
                "links": "[]",
                "mentions": mentions,
                "files": "[]",
                "formatVariant": "TEAMS",
            },
            "postType": "Standard",
            "crossPostChannels": [],
        });

        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/messages",
            self.region,
            urlencode(&target)
        );
        let _: Value = self
            .call(scope::CHAT, &url, |http, token| {
                http.post(&url).bearer_auth(token).json(&body)
            })
            .await?;
        Ok(())
    }

    /// Replaces a message's content with new text.
    pub async fn edit_message(
        &self,
        conversation_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let body = json!({
            "content": crate::html::from_text(text),
            "messagetype": "RichText/Html",
            "contenttype": "Text",
            "properties": {
                "edittime": now,
                "skypeeditedid": message_id,
            }
        });
        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/messages/{}",
            self.region,
            urlencode(conversation_id),
            urlencode(message_id)
        );
        let _: Value = self
            .call(scope::CHAT, &url, |http, token| {
                http.put(&url).bearer_auth(token).json(&body)
            })
            .await?;
        Ok(())
    }

    /// Soft-deletes a message by setting its deletetime.
    pub async fn delete_message(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp_millis().to_string();
        let body = json!({
            "properties": {
                "deletetime": now,
            }
        });
        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/messages/{}",
            self.region,
            urlencode(conversation_id),
            urlencode(message_id)
        );
        let _: Value = self
            .call(scope::CHAT, &url, |http, token| {
                http.put(&url).bearer_auth(token).json(&body)
            })
            .await?;
        Ok(())
    }

    /// Adds (`on`) or removes the user's reaction. Teams keeps reactions in
    /// the message's `emotions` property, keyed by name such as `like`.
    pub async fn set_reaction(
        &self,
        conversation_id: &str,
        message_id: &str,
        key: &str,
        on: bool,
    ) -> Result<()> {
        let url = format!(
            "{TEAMS}/api/chatsvc/{}/v1/users/ME/conversations/{}/messages/{}/properties?name=emotions",
            self.region,
            urlencode(conversation_id),
            urlencode(message_id)
        );
        let body = json!({
            "emotions": { "key": key, "value": chrono::Utc::now().timestamp_millis() }
        });
        let _: Value = self
            .call(scope::CHAT, &url, |http, token| {
                let request = if on {
                    http.put(&url)
                } else {
                    http.delete(&url)
                };
                request.bearer_auth(token).json(&body)
            })
            .await?;
        Ok(())
    }

    /// Searches message history via the Graph search API.
    pub async fn search_messages(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let query: String = query
            .chars()
            .filter(|&c| !matches!(c, '"' | '\\'))
            .collect();
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let url = "https://graph.microsoft.com/v1.0/search/query";
        let body = json!({
            "requests": [{
                "entityTypes": ["chatMessage"],
                "query": { "queryString": query },
                "from": 0,
                "size": limit.min(25),
            }]
        });
        let res: Value = self
            .call(scope::GRAPH, url, |http, token| {
                http.post(url).bearer_auth(token).json(&body)
            })
            .await?;
        let hits = res["value"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|page| page["hitsContainers"].as_array().into_iter().flatten())
            .flat_map(|container| container["hits"].as_array().into_iter().flatten())
            .filter_map(|hit| {
                let resource = &hit["resource"];
                let summary = hit["summary"].as_str().unwrap_or("").to_string();
                let channel_identity = &resource["channelIdentity"];
                let chat_id = resource["chatId"].as_str().map(str::to_string);
                let channel_id = channel_identity["channelId"].as_str().map(str::to_string);
                let conversation_id = channel_id.or(chat_id)?;
                Some(SearchHit {
                    conversation_id,
                    message_id: resource["id"].as_str()?.to_string(),
                    author: resource["from"]
                        .as_object()
                        .and_then(|f| f["user"].as_object())
                        .and_then(|u| u["displayName"].as_str())
                        .unwrap_or("Unknown")
                        .to_string(),
                    sent_at: resource["createdDateTime"].as_str().map(str::to_string),
                    snippet: summary,
                })
            })
            .collect();
        Ok(hits)
    }

    /// Directory users whose name or mail matches `query`, keyed by object id.
    pub async fn search_people(&self, query: &str, limit: usize) -> Result<Vec<(String, Person)>> {
        // Graph's $search grammar quotes each clause; a stray quote or
        // backslash would end the clause early and fail the whole request.
        let query: String = query.matches(|c| !matches!(c, '"' | '\\')).collect();
        let search = format!("\"displayName:{query}\" OR \"mail:{query}\"");
        let top = limit.to_string();
        let url = "https://graph.microsoft.com/v1.0/users";
        let body: Value = self
            .call(scope::GRAPH, url, |http, token| {
                http.get(url)
                    .query(&[
                        ("$search", search.as_str()),
                        (
                            "$select",
                            "id,displayName,userPrincipalName,mail,jobTitle,businessPhones,mobilePhone",
                        ),
                        ("$top", top.as_str()),
                    ])
                    // $search on directory objects is refused without it.
                    .header("ConsistencyLevel", "eventual")
                    .bearer_auth(token)
            })
            .await?;
        Ok(body["value"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|user| Some((user["id"].as_str()?.to_string(), graph_person(user))))
            .collect())
    }

    /// Names and UPNs for user object IDs, via Graph batch requests.
    pub async fn people(&self, ids: &[String]) -> Result<HashMap<String, Person>> {
        let mut people = HashMap::new();
        let url = "https://graph.microsoft.com/v1.0/$batch";
        for chunk in ids.chunks(GRAPH_BATCH_LIMIT) {
            let requests: Vec<Value> = chunk
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    json!({
                        "id": i.to_string(),
                        "method": "GET",
                        "url": format!(
                            "/users/{id}?$select=id,displayName,userPrincipalName,mail,jobTitle,businessPhones,mobilePhone"
                        ),
                    })
                })
                .collect();
            let batch = json!({ "requests": requests });
            let body: Value = self
                .call(scope::GRAPH, url, |http, token| {
                    http.post(url).bearer_auth(token).json(&batch)
                })
                .await?;
            for response in body["responses"].as_array().into_iter().flatten() {
                let user = &response["body"];
                if let Some(id) = user["id"].as_str() {
                    people.insert(id.to_string(), graph_person(user));
                }
            }
        }
        Ok(people)
    }
}

fn graph_person(user: &Value) -> Person {
    Person {
        display_name: user["displayName"].as_str().map(str::to_string),
        // Graph's `mail` is missing for guests; the UPN still works.
        mail: user["mail"]
            .as_str()
            .or(user["userPrincipalName"].as_str())
            .map(str::to_string),
        job_title: user["jobTitle"].as_str().map(str::to_string),
        upn: user["userPrincipalName"].as_str().map(str::to_string),
        phones: user["businessPhones"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .chain(user["mobilePhone"].as_str())
            .map(str::to_string)
            .collect(),
        photo: None,
    }
}

/// The conversation id at the end of a thread's Location, decoded, since
/// `urlencode` encodes it again on every later call.
fn thread_id_from_location(location: &str) -> Option<String> {
    let path = location.split(['?', '#']).next()?;
    let raw = path.rsplit('/').next()?.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = std::str::from_utf8(raw.get(i + 1..i + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    let id = String::from_utf8(bytes).ok()?;
    id.starts_with("19:").then_some(id)
}

// Two retries ride out Graph's short per-app bursts; a longer block (minutes)
// should surface as an error rather than freeze the UI or a tool call.
const THROTTLE_RETRIES: u32 = 2;
const MAX_THROTTLE_WAIT: Duration = Duration::from_secs(30);

/// Sends, waiting out a 429 the way Microsoft asks with Retry-After. Only
/// 429: it means the request was not processed, whereas a 503 on a send
/// may have posted the message, and retrying it would post it twice.
async fn send_throttled(build: impl Fn() -> reqwest::RequestBuilder) -> Result<reqwest::Response> {
    for attempt in 0..THROTTLE_RETRIES {
        // Query strings carry what the user typed (people search), so a
        // transport error's text keeps only the host and path.
        let res = build()
            .send()
            .await
            .map_err(|e| CoreError::Request(e.without_url()))?;
        if res.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(res);
        }
        let wait = retry_after(&res)
            .unwrap_or_else(|| Duration::from_secs(2 << attempt))
            .min(MAX_THROTTLE_WAIT);
        let path = res.url().path().to_string();
        tracing::info!(
            url = path,
            wait_secs = wait.as_secs(),
            "throttled; retrying"
        );
        tokio::time::sleep(wait).await;
    }
    build()
        .send()
        .await
        .map_err(|e| CoreError::Request(e.without_url()))
}

/// Retry-After in its seconds form; the HTTP-date form falls back to backoff.
fn retry_after(res: &reqwest::Response) -> Option<Duration> {
    let secs = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs))
}

pub(crate) async fn decode<T: DeserializeOwned>(res: reqwest::Response, url: &str) -> Result<T> {
    let status = res.status();
    let body = res.text().await?;
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if !status.is_success() {
        // Error bodies are Microsoft's error JSON, never message content.
        // Bounded and without the query, since this text reaches the log
        // and the status bar.
        let snippet: String = body.chars().take(300).collect();
        tracing::warn!(status = status.as_u16(), url = path, body = %snippet, "request failed");
        return Err(CoreError::Http {
            status: status.as_u16(),
            url: path.to_string(),
            body: snippet,
        });
    }
    // Some write endpoints answer 201 with an empty body.
    let body = if body.trim().is_empty() {
        "null"
    } else {
        &body
    };
    serde_json::from_str(body).map_err(|source| CoreError::Decode {
        url: path.to_string(),
        source,
    })
}

/// The link as it will be requested, if that's under this region's chatsvc
/// conversations. The check runs on the parsed form because the parser
/// drops tabs and newlines and resolves `..`, `%2e` and `\` before the
/// request goes out, so the raw text can look inside and land outside.
fn chat_link(link: &str, region: &str) -> Option<url::Url> {
    if region.is_empty() || link.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let url = url::Url::parse(link).ok()?;
    let prefix = format!("{TEAMS}/api/chatsvc/{region}/v1/users/ME/conversations/");
    url.as_str().starts_with(&prefix).then_some(url)
}

// Conversation IDs look like `19:abc@thread.v2`; Teams expects them unescaped
// apart from characters that would break the path.
fn urlencode(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b':'
            | b'@'
            | b';'
            | b'='
            | b',' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// How long both calendar routes refusing keeps the calendar from being
/// asked again: a tenant without one shouldn't cost two requests a fetch.
const CALENDAR_REST: Duration = Duration::from_secs(30 * 60);

/// Which calendar route to ask first, and whether to ask at all.
#[derive(Debug, Default)]
struct CalendarRoutes {
    /// The classic route answered when the current one refused.
    classic_first: bool,
    /// Both routes refused; neither is asked again before this.
    resting_until: Option<Instant>,
}

impl CalendarRoutes {
    fn resting(&self, now: Instant) -> bool {
        self.resting_until.is_some_and(|until| now < until)
    }

    fn answered(&mut self, classic: bool) {
        self.classic_first = classic;
        self.resting_until = None;
    }

    /// The second route failed too. Only a refusal like the first one's
    /// starts the rest; a timeout, server error or expired session may be
    /// gone by the next fetch.
    fn second_failed(&mut self, error: &CoreError, now: Instant) {
        if is_route_refusal(error) {
            self.resting_until = Some(now + CALENDAR_REST);
        }
    }
}

/// The answer a calendar route gives a tenant it doesn't serve.
fn is_route_refusal(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::Http {
            status: 400 | 403 | 404,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    #[test]
    fn the_calendar_rests_for_a_while_after_both_routes_refuse() {
        let now = Instant::now();
        let refused = |status| CoreError::Http {
            status,
            url: String::new(),
            body: String::new(),
        };
        let mut routes = CalendarRoutes::default();
        assert!(!routes.resting(now));
        for transient in [
            refused(500),
            refused(429),
            CoreError::SessionExpired(String::new()),
        ] {
            routes.second_failed(&transient, now);
            assert!(!routes.resting(now), "{transient}");
        }
        routes.second_failed(&refused(404), now);
        assert!(routes.resting(now + Duration::from_secs(60)));
        assert!(!routes.resting(now + CALENDAR_REST));
        routes.answered(true);
        assert!(routes.classic_first);
        assert!(!routes.resting(now));
    }

    #[test]
    fn thread_location_gives_the_bare_conversation_id() {
        let id = "19:a_b@unq.gbl.spaces";
        let base = "https://teams.microsoft.com/api/chatsvc/emea/v1/threads/";
        assert_eq!(
            thread_id_from_location(&format!("{base}{id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            thread_id_from_location(&format!("{base}19%3Aa_b%40unq.gbl.spaces?x=1#f")).as_deref(),
            Some(id)
        );
        assert_eq!(
            thread_id_from_location(base),
            None,
            "a trailing slash names nothing"
        );
        assert_eq!(thread_id_from_location(&format!("{base}19%3")), None);
    }

    /// Answers each connection with the next canned response, then stops.
    fn serve(responses: &'static [&'static str]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        url
    }

    #[tokio::test]
    async fn a_429_is_retried_after_the_wait_it_asks_for() {
        let url = serve(&[
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        ]);
        let http = reqwest::Client::new();
        let res = send_throttled(|| http.get(&url)).await.unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn a_503_is_not_retried() {
        let url = serve(&[
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ]);
        let http = reqwest::Client::new();
        let res = send_throttled(|| http.get(&url)).await.unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    }

    fn is_chat_link(link: &str, region: &str) -> bool {
        chat_link(link, region).is_some()
    }

    #[test]
    fn only_chatsvc_links_in_our_region_get_the_token() {
        let ok = "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/19:a@thread.v2/messages?startTime=1&syncState=x&pageSize=200";
        assert!(is_chat_link(ok, "emea"));
        assert!(!is_chat_link(ok, "amer"));
        assert!(!is_chat_link(ok, ""));
        // Parsing only tidies it; it still lands in the same place.
        assert!(is_chat_link(
            "HTTPS://TEAMS.MICROSOFT.COM/api/chatsvc/emea/v1/users/ME/conversations/c/messages",
            "emea"
        ));
        for bad in [
            "https://evil.example/api/chatsvc/emea/v1/users/ME/conversations/c/messages",
            "https://teams.microsoft.com.evil.example/api/chatsvc/emea/v1/users/ME/conversations/c",
            "http://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/c/messages",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/properties",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/../../../x",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/c\\..\\..\\x",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/.\t./.\t./x",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/.\n./.\r./x",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/c /messages",
            "https://teams.microsoft.com:444/api/chatsvc/emea/v1/users/ME/conversations/c",
            "https://user@teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/c",
            "HTTPS://TEAMS.MICROSOFT.COM/api/chatsvc/emea/v1/users/ME/conversations/%2e%2e/%2e%2e/x",
            "https://teams.microsoft.com/api/chatsvc/emea/v1/users/ME/conversations/%2E%2e/%2e./x",
            "",
        ] {
            assert!(!is_chat_link(bad, "emea"), "{bad}");
        }
    }
}
