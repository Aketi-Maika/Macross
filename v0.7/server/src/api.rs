// SPDX-License-Identifier: CPAL-1.0
//! REST API とログインセッション

use crate::config::IceServer;
use crate::mail::{self, MailUpdate, MailView};
use crate::metrics::Metrics;
use crate::users;
use crate::radio::{ChannelDef, MAX_CHANNELS};
use crate::tts::Voice;
use crate::users::{random_token, AuthUser, LoginError, UserView, SUPERUSER_ID};
use crate::audit::Target;
use crate::AppState;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{async_trait, Json};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const COOKIE: &str = "macross_session";

pub struct ApiError(StatusCode, String, Option<u64>);

impl ApiError {
    fn new(code: StatusCode, msg: impl Into<String>) -> Self {
        Self(code, msg.into(), None)
    }
    /// 試行制限・混雑（HTTP 429。Retry-After に待つ秒数を付ける）
    fn too_many(msg: impl Into<String>, wait: Duration) -> Self {
        Self(StatusCode::TOO_MANY_REQUESTS, msg.into(), Some(wait.as_secs().max(1)))
    }
    fn bad(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "ログインしてください")
    }
    fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, msg)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut res = (self.0, Json(json!({ "error": self.1 }))).into_response();
        if let Some(secs) = self.2 {
            res.headers_mut().insert(header::RETRY_AFTER, secs.into());
        }
        res
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::bad(e.to_string())
    }
}

type ApiResult<T> = Result<T, ApiError>;

/// 送信元の IP（試行制限に使う）。サーバは Caddy の後ろで待ち受けるので、Caddy が付ける X-Real-IP を使う。
/// ただし接続元がこのマシン（ループバック）のときだけ信じる（直接公開した構成でヘッダを偽装されないように）
fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> String {
    if peer.ip().is_loopback() {
        if let Some(ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()) {
            return ip.to_string();
        }
    }
    peer.ip().to_string()
}

/// Argon2 の同時実行の枠を取る（3 秒待っても空かなければ 429）
async fn argon2_permit(st: &AppState) -> ApiResult<tokio::sync::SemaphorePermit<'_>> {
    match tokio::time::timeout(Duration::from_secs(3), st.argon2.acquire()).await {
        Ok(Ok(p)) => Ok(p),
        _ => {
            Metrics::inc(&st.metrics.login_rate_limited_total);
            Err(ApiError::too_many("ただいま混み合っています。少し待ってからもう一度お試しください", Duration::from_secs(5)))
        }
    }
}

/// ログイン中ユーザ（無効化されたユーザは弾く）
pub struct CurrentUser(pub AuthUser);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        let jar = CookieJar::from_headers(&parts.headers);
        let token = jar.get(COOKIE).map(|c| c.value().to_string()).ok_or_else(ApiError::unauthorized)?;
        let uid = st.sessions.get(&token).ok_or_else(ApiError::unauthorized)?;
        let user = st.users.get(&uid).ok_or_else(ApiError::unauthorized)?;
        Ok(CurrentUser(user))
    }
}

/// パスワード変更済みのログインユーザ
pub struct ActiveUser(pub AuthUser);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for ActiveUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        let CurrentUser(u) = CurrentUser::from_request_parts(parts, st).await?;
        if u.must_change {
            return Err(ApiError::forbidden("初期パスワードを変更してください"));
        }
        Ok(ActiveUser(u))
    }
}

/// admin
pub struct AdminUser(pub AuthUser);

#[async_trait]
impl FromRequestParts<Arc<AppState>> for AdminUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &Arc<AppState>) -> Result<Self, Self::Rejection> {
        let ActiveUser(u) = ActiveUser::from_request_parts(parts, st).await?;
        if !u.admin {
            return Err(ApiError::forbidden("admin 権限が必要です"));
        }
        Ok(AdminUser(u))
    }
}

#[derive(Serialize)]
pub struct PublicConfig {
    ice_servers: Vec<IceServer>,
    tts: bool,
    tts_max_chars: usize,
    /// 位置情報（GPS）を送る
    location: bool,
    /// 音声の運び方（webrtc / websocket）
    audio_transport: crate::config::AudioTransport,
    /// デモ: 一般ユーザーはパスワードなしで入室できる
    open_entry: bool,
}

pub async fn config(State(st): State<Arc<AppState>>) -> Json<PublicConfig> {
    Json(PublicConfig {
        ice_servers: st.cfg.janus.ice_servers.clone(),
        tts: st.tts.available(),
        tts_max_chars: st.tts.max_chars(),
        location: st.cfg.location.enabled,
        audio_transport: st.cfg.audio.transport,
        open_entry: st.cfg.demo.open_entry,
    })
}

#[derive(Deserialize)]
pub struct LoginReq {
    id: String,
    password: String,
}

pub async fn login(
    State(st): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<LoginReq>,
) -> ApiResult<(CookieJar, Json<AuthUser>)> {
    let (login_id, password) = (req.id.trim().to_string(), req.password.clone());
    // 既存の ID には必ずパスワードを求める（デモでパスワードなしで入れるのは、新しいゲスト ID の発行だけ。v0.7）
    if password.is_empty() {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "パスワードを入力してください"));
    }
    // 試行制限（送信元 IP・アカウント）。止めている間は Argon2 を計算せずに断る
    let ip = client_ip(peer, &headers);
    let account = st.users.internal_id_of(&login_id).unwrap_or_else(|| crate::limiter::account_key(&login_id));
    if let Err(wait) = st.limiter.check_login(&ip, &account, Instant::now()) {
        Metrics::inc(&st.metrics.login_rate_limited_total);
        tracing::warn!("ログインの試行制限: ip={ip} id={login_id}（あと {} 秒）", wait.as_secs());
        return Err(ApiError::too_many(
            format!("ログインの失敗が続いたため、しばらくログインできません。{} 秒ほど待ってからお試しください", wait.as_secs().max(1)),
            wait,
        ));
    }
    // Argon2 の計算は重いので、同時に動かす数を絞り、通信を処理するスレッドを塞がないよう別スレッドで行う
    let permit = argon2_permit(&st).await?;
    let st2 = st.clone();
    let id2 = login_id.clone();
    let result = tokio::task::spawn_blocking(move || st2.users.authenticate(&id2, &password))
        .await
        .map_err(|e| ApiError::bad(format!("ログイン処理に失敗しました: {e}")))?;
    drop(permit);
    let user = match result {
        Ok(u) => {
            Metrics::inc(&st.metrics.login_success_total);
            st.limiter.login_succeeded(&account);
            u
        }
        Err(e) => {
            Metrics::inc(&st.metrics.login_failure_total);
            st.limiter.login_failed(&ip, &account, Instant::now());
            tokio::time::sleep(Duration::from_millis(500)).await;
            return Err(match e {
                LoginError::Invalid => ApiError::new(StatusCode::UNAUTHORIZED, "ID またはパスワードが違います"),
                LoginError::Disabled => ApiError::forbidden("この ID は無効化されています"),
            });
        }
    };
    let token = random_token(48);
    st.sessions.insert(&token, &user.id);
    tracing::info!("ログイン: {} ({})", user.name, user.display_id);
    Ok((jar.add(session_cookie(&st, token)), Json(user)))
}

fn full_error(st: &AppState) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("ただいま満員です（{} 人）。パスワードなしでは入室できません。しばらく待つか、ID とパスワードでログインしてください", st.cfg.limits.max_connections),
    )
}

#[derive(Deserialize)]
pub struct GuestReq {
    #[serde(default)]
    name: String,
}

/// デモ: パスワードなしで入室する（一般 ID を自動発行してログイン）。接続上限に達していれば断る
pub async fn guest(
    State(st): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<GuestReq>,
) -> ApiResult<(CookieJar, Json<AuthUser>)> {
    if !st.cfg.demo.open_entry {
        return Err(ApiError::forbidden("パスワードなしの入室は受け付けていません"));
    }
    if st.radio.is_full(None) {
        return Err(full_error(&st));
    }
    // 同じ送信元から ID を作り続けられないようにする
    let ip = client_ip(peer, &headers);
    if let Err(wait) = st.limiter.check_guest(&ip, Instant::now()) {
        Metrics::inc(&st.metrics.login_rate_limited_total);
        tracing::warn!("ゲスト入室の制限: ip={ip}（あと {} 秒）", wait.as_secs());
        return Err(ApiError::too_many(
            format!("短い間に何度も入室しています。{} 秒ほど待ってからお試しください", wait.as_secs().max(1)),
            wait,
        ));
    }
    let user = st.users.create_guest(&req.name, st.cfg.demo.max_guests).map_err(|e| ApiError::bad(e.to_string()))?;
    Metrics::inc(&st.metrics.login_success_total);
    st.audit.log(&user, "ゲスト入室", Some(Target { uid: &user.id, id: &user.display_id, name: &user.name }), "デモ: パスワードなしで入室（ID を自動発行）");
    let token = random_token(48);
    st.sessions.insert(&token, &user.id);
    tracing::info!("ゲスト入室: {} ({})", user.name, user.display_id);
    Ok((jar.add(session_cookie(&st, token)), Json(user)))
}

pub async fn logout(State(st): State<Arc<AppState>>, jar: CookieJar) -> (CookieJar, StatusCode) {
    if let Some(c) = jar.get(COOKIE) {
        st.sessions.remove(c.value());
        st.radio.kick_session(&crate::sessions::hash(c.value()), "ログアウトしました");
    }
    (jar.remove(Cookie::build((COOKIE, "")).path("/")), StatusCode::NO_CONTENT)
}

/// ログイン Cookie（Max-Age 付き。ブラウザを閉じても・端末の画面を消しても残る）
fn session_cookie(st: &AppState, token: String) -> Cookie<'static> {
    Cookie::build((COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Strict)
        .secure(st.cfg.server.cookie_secure)
        .max_age(time::Duration::seconds(st.sessions.ttl_secs()))
        .build()
}

/// ページを開いたときに呼ばれる。期限が半分を切っていたら延長する（使っている間はログインしたまま）
pub async fn me(State(st): State<Arc<AppState>>, jar: CookieJar, CurrentUser(u): CurrentUser) -> (CookieJar, Json<AuthUser>) {
    let token = jar.get(COOKIE).map(|c| c.value().to_string());
    match token {
        Some(t) if st.sessions.touch(&t) => (jar.add(session_cookie(&st, t)), Json(u)),
        _ => (jar, Json(u)),
    }
}

#[derive(Deserialize)]
pub struct PasswordReq {
    current: String,
    new: String,
}

pub async fn change_password(
    State(st): State<Arc<AppState>>,
    jar: CookieJar,
    CurrentUser(u): CurrentUser,
    Json(req): Json<PasswordReq>,
) -> ApiResult<Json<AuthUser>> {
    let permit = argon2_permit(&st).await?;
    let st2 = st.clone();
    let id = u.id.clone();
    tokio::task::spawn_blocking(move || st2.users.change_password(&id, &req.current, &req.new))
        .await
        .map_err(|e| ApiError::bad(format!("パスワード変更に失敗しました: {e}")))??;
    drop(permit);
    // 変更した端末（いまのセッション）だけを残し、ほかの端末のログインと無線の接続は切る（v0.7）
    let keep = jar.get(COOKIE).map(|c| crate::sessions::hash(c.value())).unwrap_or_default();
    st.sessions.remove_user_except(&u.id, Some(&keep));
    st.radio.kick_user_except_session(&u.id, &keep, "パスワードが変更されたため、もう一度ログインしてください");
    let user = st.users.get(&u.id).ok_or_else(ApiError::unauthorized)?;
    Ok(Json(user))
}

/// 自分の読み上げの声
pub async fn my_voice(State(st): State<Arc<AppState>>, ActiveUser(u): ActiveUser) -> Json<Option<Voice>> {
    Json(st.tts.voice_for(&u.id))
}

pub async fn list_channels(State(st): State<Arc<AppState>>, _: AdminUser) -> Json<serde_json::Value> {
    let channels: Vec<_> = st
        .radio
        .channels()
        .into_iter()
        .map(|c| json!({ "id": c.id, "name": c.name, "max_speakers": c.max_speakers, "room": st.radio.room_of(c.id) }))
        .collect();
    Json(json!({
        "channels": channels,
        "max_channels": MAX_CHANNELS,
        "max_connections": st.cfg.limits.max_connections,
    }))
}

#[derive(Deserialize)]
pub struct CreateChannelReq {
    name: String,
    #[serde(default = "one")]
    max_speakers: usize,
}

fn one() -> usize {
    1
}

pub async fn create_channel(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<CreateChannelReq>,
) -> ApiResult<Json<ChannelDef>> {
    let def = st.radio.create_channel(&req.name, req.max_speakers)?;
    st.audit.log(&admin, "チャンネル作成", None, &format!("{} {} / 発言枠 {}", def.id, def.name, def.max_speakers));
    // Janus のルームは参加時にも作るので、ここでの失敗は警告のみ
    let room = st.radio.room_of(def.id);
    if let Err(e) = st.janus.ensure_room(room, &def.name, st.cfg.audio.sampling_rate).await {
        tracing::warn!("ルーム {room} の作成に失敗: {e:#}");
    }
    Ok(Json(def))
}

#[derive(Deserialize)]
pub struct UpdateChannelReq {
    name: Option<String>,
    max_speakers: Option<usize>,
}

pub async fn update_channel(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<u32>,
    Json(req): Json<UpdateChannelReq>,
) -> ApiResult<Json<ChannelDef>> {
    let def = st.radio.update_channel(id, req.name.as_deref(), req.max_speakers)?;
    st.audit.log(&admin, "チャンネル変更", None, &format!("{id} {} / 発言枠 {}", def.name, def.max_speakers));
    Ok(Json(def))
}

pub async fn delete_channel(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<u32>,
) -> ApiResult<StatusCode> {
    let def = st.radio.delete_channel(id)?;
    st.users.forget_channel(id)?;
    st.audit.log(&admin, "チャンネル削除", None, &format!("{id} {}", def.name));
    // ルームを破棄すると参加者に destroyed イベントが届き、各接続が受聴口を外す
    let room = st.radio.room_of(id);
    if let Err(e) = st.janus.destroy_room(room).await {
        tracing::warn!("ルーム {room} の削除に失敗: {e:#}");
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_users(State(st): State<Arc<AppState>>, _: AdminUser) -> Json<Vec<UserView>> {
    Json(st.users.list())
}

#[derive(Deserialize)]
pub struct CreateUserReq {
    /// 登録するイベント（空なら 0000）
    #[serde(default)]
    event: String,
    name: String,
    #[serde(default)]
    furigana: String,
    #[serde(default)]
    email: String,
    /// 初期パスワードをメールで送る
    #[serde(default)]
    send_mail: bool,
}

/// 初期パスワードのメールを送り、結果を "sent" / "skipped" / エラー文で返す
async fn mail_password(st: &AppState, id: &str, name: &str, email: &str, password: &str, reset: bool, send: bool) -> String {
    if !send {
        return "skipped".into();
    }
    if email.trim().is_empty() {
        return "メールアドレスが未登録のため送信していません".into();
    }
    let (subject, body) = mail::initial_password_mail(name, id, password, &mail::login_url(&st.cfg.server.domain), reset);
    match st.mailer.send(email, &subject, body).await {
        Ok(()) => {
            tracing::info!("ID {id} に初期パスワードをメールで送信しました");
            "sent".into()
        }
        Err(e) => {
            tracing::warn!("ID {id} へのメール送信に失敗: {e:#}");
            format!("{e}")
        }
    }
}

pub async fn create_user(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<CreateUserReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let (id, disp, password) = tokio::task::block_in_place(|| st.users.create_user(&req.event, &req.name, &req.furigana, &req.email, &admin))?;
    let detail = if req.email.trim().is_empty() { String::new() } else { format!("メール {}", req.email.trim()) };
    st.audit.log(&admin, "ID 発行", Some(Target { uid: &id, id: &disp, name: req.name.trim() }), &detail);
    let mail = mail_password(&st, &disp, req.name.trim(), &req.email, &password, false, req.send_mail).await;
    Ok(Json(json!({ "id": id, "display_id": disp, "initial_password": password, "mail": mail })))
}

/// 一括登録用 CSV のテンプレート（Excel で開けるよう BOM 付き UTF-8）
pub async fn users_template(_: AdminUser) -> Response {
    let body = format!(
        "\u{feff}{}\r\n{}山田 太郎,やまだ たろう,taro@example.com\r\n",
        users::IMPORT_HEADER.join(","),
        users::IMPORT_EXAMPLE_PREFIX
    );
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"macross_users_template.csv\""),
        ],
        body,
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct ImportReq {
    /// 登録するイベント（空なら 0000）
    #[serde(default)]
    event: String,
    csv: String,
    #[serde(default)]
    send_mail: bool,
}

/// CSV で一括登録（人数の上限なし）。全行を検証してから、全員を 1 度に登録する。
/// メールは登録のあとに別タスクで順に送る（送信中にブラウザとの通信が切れても、全員に送り終える）
pub async fn import_users(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<ImportReq>,
) -> ApiResult<Json<serde_json::Value>> {
    // 失敗した理由をログにも残す（画面のエラー表示を見落としても、あとで確かめられるように）
    let rows = users::parse_import(&req.csv).inspect_err(|e| st.audit.log(&admin, "CSV 登録（失敗）", None, &format!("{e:#}")))?;
    let created = tokio::task::block_in_place(|| st.users.create_users(&req.event, &rows, &admin))
        .inspect_err(|e| st.audit.log(&admin, "CSV 登録（失敗）", None, &format!("{e:#}")))?;
    st.audit.log(
        &admin,
        "CSV 一括登録",
        None,
        &format!(
            "{} 人: {}〜{}",
            created.len(),
            created.first().map(|c| c.1.as_str()).unwrap_or(""),
            created.last().map(|c| c.1.as_str()).unwrap_or("")
        ),
    );
    for (r, (id, disp, _)) in rows.iter().zip(&created) {
        let detail = if r.email.trim().is_empty() { "CSV".to_string() } else { format!("CSV / メール {}", r.email.trim()) };
        st.audit.log(&admin, "ID 発行", Some(Target { uid: id, id: disp, name: r.name.trim() }), &detail);
    }
    tracing::info!(
        "CSV で {} 人を登録: {}〜{} (by {})",
        created.len(),
        created.first().map(|c| c.1.as_str()).unwrap_or(""),
        created.last().map(|c| c.1.as_str()).unwrap_or(""),
        admin.display_id
    );
    let send = req.send_mail;
    let st2 = st.clone();
    let list: Vec<(String, String, String, String, String)> = rows
        .into_iter()
        .zip(created)
        .map(|(r, (id, display, pw))| (id, display, r.name.trim().to_string(), r.email.trim().to_string(), pw))
        .collect();
    let task = tokio::spawn(async move {
        let mut out = vec![];
        for (id, display, name, email, password) in list {
            let mail = mail_password(&st2, &display, &name, &email, &password, false, send).await;
            out.push(json!({ "id": id, "display_id": display, "name": name, "email": email, "initial_password": password, "mail": mail }));
        }
        out
    });
    let out = task.await.map_err(|e| ApiError::from(anyhow::anyhow!("メール送信の処理が異常終了しました: {e}")))?;
    Ok(Json(json!({ "users": out })))
}

pub async fn get_mail(State(st): State<Arc<AppState>>, _: AdminUser) -> Json<MailView> {
    Json(st.mailer.view())
}

pub async fn put_mail(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<MailUpdate>,
) -> ApiResult<StatusCode> {
    st.mailer.update(req)?;
    st.audit.log(&admin, "メール設定の変更", None, "");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct MailTestReq {
    to: String,
}

pub async fn test_mail(
    State(st): State<Arc<AppState>>,
    _: AdminUser,
    Json(req): Json<MailTestReq>,
) -> ApiResult<StatusCode> {
    let body = format!(
        "Macross からのテストメールです。\nこのメールが届いていれば、メール設定は正しく動作しています。\n\nURL: {}\n",
        mail::login_url(&st.cfg.server.domain)
    );
    st.mailer.send(&req.to, "【Macross】テストメール", body).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct UpdateUserReq {
    admin: Option<bool>,
    disabled: Option<bool>,
}

pub async fn update_user(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateUserReq>,
) -> ApiResult<StatusCode> {
    if id == admin.id && (req.admin == Some(false) || req.disabled == Some(true)) {
        return Err(ApiError::bad("自分自身の admin 権限の解除・無効化はできません"));
    }
    if st.users.is_superuser(&id) {
        return Err(ApiError::forbidden(format!("スーパーユーザー（{SUPERUSER_ID}）の権限は変更できません")));
    }
    if req.admin.is_some() && !admin.superuser {
        return Err(ApiError::forbidden(format!("admin 権限の付与・解除はスーパーユーザー（{SUPERUSER_ID}）だけができます")));
    }
    check_target(&st, &admin, &id)?;
    st.users.update_flags(&id, req.admin, req.disabled)?;
    if req.admin.is_some() {
        // admin はすべてのチャンネルを使える。権限の変更を接続中のページに反映する
        // （割り込みの強さ・発言者欄の「管理者」表示・ブラウザのメニューもすぐ切り替える）
        st.radio.set_access(&id, st.users.channels_of(&id));
        if let Some(u) = st.users.get(&id) {
            st.radio.set_role(&id, u.admin, u.superuser);
        }
    }
    if req.disabled == Some(true) {
        // 無効化したユーザのログインセッションを破棄し、無線も切断する
        st.sessions.remove_user(&id);
        st.radio.kick_user(&id, "この ID は管理者により無効化されました");
    }
    let (tname, _) = st.users.contact(&id).unwrap_or_default();
    let tdisp = st.users.display_of(&id);
    if let Some(a) = req.admin {
        st.audit.log(&admin, if a { "管理者の付与" } else { "管理者の解除" }, Some(Target { uid: &id, id: &tdisp, name: &tname }), "");
    }
    if let Some(d) = req.disabled {
        st.audit.log(&admin, if d { "無効化" } else { "有効化" }, Some(Target { uid: &id, id: &tdisp, name: &tname }), "");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ProfileReq {
    name: Option<String>,
    furigana: Option<String>,
    email: Option<String>,
}

/// 名前・ふりがな・メールアドレスの変更。自分自身と一般ユーザは admin が、0000 と他の admin はスーパーユーザーが変更できる
pub async fn update_profile(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ProfileReq>,
) -> ApiResult<Json<serde_json::Value>> {
    if id != admin.id {
        if st.users.is_superuser(&id) && !admin.superuser {
            return Err(ApiError::forbidden(format!("スーパーユーザー（{SUPERUSER_ID}）の名前・メールアドレスはスーパーユーザーだけが変更できます")));
        }
        check_target(&st, &admin, &id)?;
    }
    let before = st.users.contact(&id).map(|(_, e)| e).unwrap_or_default();
    let name = st.users.update_profile(&id, req.name.as_deref(), req.furigana.as_deref(), req.email.as_deref())?;
    st.radio.rename(&id, &name);
    let email = st.users.contact(&id).map(|(_, e)| e).unwrap_or_default();
    let tdisp = st.users.display_of(&id);
    let mut detail = format!("名前 {name}");
    if email != before {
        detail.push_str(&format!(" / メール {before} → {email}"));
    }
    st.audit.log(&admin, "名前・メールの変更", Some(Target { uid: &id, id: &tdisp, name: &name }), &detail);
    Ok(Json(serde_json::json!({ "id": id, "name": name, "email": email })))
}

/// パスワードリセット。新しい初期パスワードを発行し、そのユーザのログインセッションを破棄する
#[derive(Deserialize, Default)]
pub struct ResetReq {
    #[serde(default)]
    send_mail: bool,
}

pub async fn reset_password(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
    req: Option<Json<ResetReq>>,
) -> ApiResult<Json<serde_json::Value>> {
    let req = req.map(|j| j.0).unwrap_or_default();
    if id == admin.id {
        return Err(ApiError::bad("自分のパスワードは「パスワード変更」から変更してください"));
    }
    if st.users.is_superuser(&id) {
        return Err(ApiError::forbidden(format!(
            "スーパーユーザー（{SUPERUSER_ID}）のパスワードは管理画面からはリセットできません（README の「0000 のパスワードを忘れたとき」を参照）"
        )));
    }
    check_target(&st, &admin, &id)?;
    let password = tokio::task::block_in_place(|| st.users.reset_password(&id))?;
    st.sessions.remove_user(&id);
    st.radio.kick_user(&id, "パスワードがリセットされたため、もう一度ログインしてください");
    let disp = st.users.display_of(&id);
    let (name, email) = st.users.contact(&id).unwrap_or_default();
    st.audit.log(&admin, "パスワードリセット", Some(Target { uid: &id, id: &disp, name: &name }), "");
    let mail = mail_password(&st, &disp, &name, &email, &password, true, req.send_mail).await;
    Ok(Json(json!({ "id": id, "display_id": disp, "initial_password": password, "mail": mail })))
}

/// 他の admin の無効化・パスワードリセットはスーパーユーザーだけができる
fn check_target(st: &AppState, actor: &AuthUser, id: &str) -> ApiResult<()> {
    if actor.superuser {
        return Ok(());
    }
    let target_admin = st.users.list().iter().any(|u| u.id == id && u.admin);
    if target_admin {
        return Err(ApiError::forbidden(format!("他の admin の操作はスーパーユーザー（{SUPERUSER_ID}）だけができます")));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct ChannelsReq {
    /// true ならすべてのチャンネル（今後追加するものも含む）
    all: bool,
    #[serde(default)]
    channels: Vec<u32>,
}

/// ユーザが使えるチャンネルを設定（admin は常にすべて）
pub async fn set_user_channels(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<ChannelsReq>,
) -> ApiResult<StatusCode> {
    if st.users.list().iter().any(|u| u.id == id && u.admin) {
        return Err(ApiError::bad("admin はすべてのチャンネルを使えます（制限するには admin を外してください）"));
    }
    let channels = if req.all {
        None
    } else {
        let exists: Vec<u32> = st.radio.channels().iter().map(|c| c.id).collect();
        if let Some(bad) = req.channels.iter().find(|c| !exists.contains(c)) {
            return Err(ApiError::bad(format!("チャンネル {bad} はありません")));
        }
        Some(req.channels.clone())
    };
    st.users.set_channels(&id, channels.clone())?;
    st.radio.set_access(&id, channels.clone());
    let (tname, _) = st.users.contact(&id).unwrap_or_default();
    st.audit.log(
        &admin,
        "使えるチャンネルの変更",
        Some(Target { uid: &id, id: &st.users.display_of(&id), name: &tname }),
        &channels.as_ref().map(|c| format!("{c:?}")).unwrap_or_else(|| "すべて".into()),
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct LocationsQuery {
    /// 履歴の期間（時間）。0 = 履歴なし、省略時 24
    hours: Option<i64>,
}

/// 地図: 接続中の人の位置と、位置の記録（GNSS ログ CSV）から読んだ履歴
pub async fn locations(
    State(st): State<Arc<AppState>>,
    _: AdminUser,
    axum::extract::Query(q): axum::extract::Query<LocationsQuery>,
) -> Json<serde_json::Value> {
    let users = st.radio.positions();
    let loc = &st.cfg.location;
    let now = chrono::Utc::now().timestamp_millis();
    let max_hours = i64::from(loc.retention_days.max(1)) * 24;
    let hours = q.hours.unwrap_or(24).clamp(0, max_hours);
    let history = if hours == 0 {
        vec![]
    } else {
        let gnss = st.gnss.clone();
        let since = now - hours * 3_600_000;
        tokio::task::spawn_blocking(move || gnss.read_since(since)).await.unwrap_or_default()
    };
    Json(json!({
        "enabled": loc.enabled,
        "now": now,
        "users": users,
        "hours": hours,
        "history": history,
        "max_points": crate::gnss::MAX_POINTS,
        "dates": st.gnss.dates(),
        "geocode": st.geocoder.enabled(),
        "record_interval_secs": loc.record_interval_secs,
        "map": {
            "base_tiles": loc.base_tiles,
            "photo_tiles": loc.photo_tiles,
            "buildings_tilejson": loc.buildings_tilejson,
            "terrain_tiles": loc.terrain_tiles,
            "glyphs": loc.glyphs,
        },
    }))
}

#[derive(Deserialize)]
pub struct GeocodeQuery {
    lat: f64,
    lon: f64,
}

/// 地図で押した点の住所（国土地理院の逆ジオコーダ。取れなければ address は null）
pub async fn geocode(
    State(st): State<Arc<AppState>>,
    _: AdminUser,
    axum::extract::Query(q): axum::extract::Query<GeocodeQuery>,
) -> Json<serde_json::Value> {
    let address = st.geocoder.address(q.lat, q.lon).await;
    Json(json!({ "address": address }))
}

/// 位置の記録（GNSS ログ）の CSV をダウンロード（/api/admin/gnss/2026-11-14.csv）
pub async fn gnss_csv(State(st): State<Arc<AppState>>, _: AdminUser, Path(file): Path<String>) -> ApiResult<Response> {
    let date = file.strip_suffix(".csv").unwrap_or(&file);
    let path = st.gnss.file_of(date).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "その日の記録はありません"))?;
    let bytes = tokio::fs::read(&path).await.map_err(|e| ApiError::bad(e.to_string()))?;
    let name = format!("macross_gnss_{date}.csv");
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        bytes,
    )
        .into_response())
}

/// 管理画面に出すサーバ情報（設定ファイルの場所など）
pub async fn system(State(st): State<Arc<AppState>>, _: AdminUser) -> Json<serde_json::Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "config_path": st.config_path_display,
    }))
}

/// Caddy の forward_auth 用。admin でログインしていれば 204（File Browser・Grafana へのアクセスを許可）
#[derive(Deserialize)]
pub struct BulkReq {
    /// 内部用 ID
    ids: Vec<String>,
    /// delete / disable / enable / reset / admin_on / admin_off / channels
    action: String,
    /// reset: 新しい初期パスワードをメールで送る
    #[serde(default)]
    send_mail: bool,
    /// channels: 使えるチャンネル（None = すべて）
    #[serde(default)]
    channels: Option<Vec<u32>>,
}

/// 選んだユーザーへの一括操作。操作できない人は理由を付けて飛ばし、ほかの人には実行する
pub async fn bulk_users(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<BulkReq>,
) -> ApiResult<Json<serde_json::Value>> {
    const ACTIONS: [&str; 7] = ["delete", "disable", "enable", "reset", "admin_on", "admin_off", "channels"];
    if !ACTIONS.contains(&req.action.as_str()) {
        return Err(ApiError::bad("不明な操作です"));
    }
    if req.ids.is_empty() {
        return Err(ApiError::bad("ユーザーを選んでください"));
    }
    if matches!(req.action.as_str(), "admin_on" | "admin_off") && !admin.superuser {
        return Err(ApiError::forbidden(format!("admin 権限の付与・解除はスーパーユーザー（{SUPERUSER_ID}）だけができます")));
    }
    if req.action == "channels" {
        if let Some(list) = &req.channels {
            let valid: Vec<u32> = st.radio.channels().iter().map(|c| c.id).collect();
            if list.iter().any(|c| !valid.contains(c)) {
                return Err(ApiError::bad("存在しないチャンネルが含まれています"));
            }
        }
    }
    let all = st.users.list();
    let mut results = vec![];
    let mut targets = vec![];
    let mut seen = std::collections::HashSet::new();
    for id in &req.ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(u) = all.iter().find(|u| &u.id == id) else {
            results.push(json!({ "id": id, "display_id": id, "name": "", "result": "存在しません" }));
            continue;
        };
        let skip = if u.superuser {
            Some("スーパーユーザーは対象外です")
        } else if u.id == admin.id && req.action != "enable" {
            Some("自分自身は対象外です")
        } else if u.admin && !admin.superuser {
            Some("他の admin はスーパーユーザーだけが操作できます")
        } else if req.action == "channels" && u.admin {
            Some("admin は常にすべてのチャンネルを使えます")
        } else {
            None
        };
        match skip {
            Some(why) => results.push(json!({ "id": u.id, "display_id": u.display_id, "name": u.name, "result": why })),
            None => targets.push(u.clone()),
        }
    }

    let mut mails = vec![];
    match req.action.as_str() {
        "delete" => {
            for u in &targets {
                st.sessions.remove_user(&u.id);
                st.radio.kick_user(&u.id, "この ID は管理者により削除されました");
            }
            let ids: Vec<String> = targets.iter().map(|u| u.id.clone()).collect();
            st.users.delete_users(&ids)?;
            for u in &targets {
                results.push(json!({ "id": u.id, "display_id": u.display_id, "name": u.name, "result": "ok" }));
            }
        }
        "disable" | "enable" => {
            let disable = req.action == "disable";
            for u in &targets {
                st.users.update_flags(&u.id, None, Some(disable))?;
                if disable {
                    st.sessions.remove_user(&u.id);
                    st.radio.kick_user(&u.id, "この ID は管理者により無効化されました");
                }
                results.push(json!({ "id": u.id, "display_id": u.display_id, "name": u.name, "result": "ok" }));
            }
        }
        "admin_on" | "admin_off" => {
            let on = req.action == "admin_on";
            for u in &targets {
                st.users.update_flags(&u.id, Some(on), None)?;
                st.radio.set_access(&u.id, st.users.channels_of(&u.id));
                st.radio.set_role(&u.id, on, false);
                results.push(json!({ "id": u.id, "display_id": u.display_id, "name": u.name, "result": "ok" }));
            }
        }
        "channels" => {
            for u in &targets {
                st.users.set_channels(&u.id, req.channels.clone())?;
                st.radio.set_access(&u.id, st.users.channels_of(&u.id));
                results.push(json!({ "id": u.id, "display_id": u.display_id, "name": u.name, "result": "ok" }));
            }
        }
        _ => {
            // reset: パスワードを発行してログアウトさせ、メールはあとで順に送る
            for u in &targets {
                let password = tokio::task::block_in_place(|| st.users.reset_password(&u.id))?;
                st.sessions.remove_user(&u.id);
                st.radio.kick_user(&u.id, "パスワードがリセットされたため、もう一度ログインしてください");
                mails.push((u.id.clone(), u.display_id.clone(), u.name.clone(), u.email.clone(), password));
            }
        }
    }
    if !mails.is_empty() {
        let st2 = st.clone();
        let send = req.send_mail;
        let task = tokio::spawn(async move {
            let mut out = vec![];
            for (id, display, name, email, password) in mails {
                let mail = mail_password(&st2, &display, &name, &email, &password, true, send).await;
                out.push(json!({ "id": id, "display_id": display, "name": name, "result": "ok", "initial_password": password, "mail": mail }));
            }
            out
        });
        results.extend(task.await.map_err(|e| ApiError::from(anyhow::anyhow!("メール送信の処理が異常終了しました: {e}")))?);
    }
    let done = results.iter().filter(|r| r["result"] == "ok").count();
    let label = match req.action.as_str() {
        "delete" => "削除",
        "disable" => "無効化",
        "enable" => "有効化",
        "reset" => "パスワードリセット",
        "admin_on" => "管理者の付与",
        "admin_off" => "管理者の解除",
        _ => "使えるチャンネルの変更",
    };
    for r in results.iter().filter(|r| r["result"] == "ok") {
        let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
        let detail = if req.action == "channels" {
            format!("一括 / {}", req.channels.as_ref().map(|c| format!("{c:?}")).unwrap_or_else(|| "すべて".into()))
        } else {
            "一括".to_string()
        };
        st.audit.log(&admin, label, Some(Target { uid: &s("id"), id: &s("display_id"), name: &s("name") }), &detail);
    }
    Ok(Json(json!({ "action": req.action, "done": done, "results": results, "gaps": st.users.gaps() })))
}

/// 表示用 ID を 1, 2, 3… の連番に付け直す（削除で欠番ができたとき）。ログイン ID が変わった人の一覧を返す
#[derive(Deserialize)]
pub struct RenumberReq {
    #[serde(default)]
    event: String,
}

pub async fn renumber_users(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<RenumberReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let changed = st.users.renumber(&req.event)?;
    for (id, _, new) in &changed {
        st.radio.set_display(id, new);
    }
    st.audit.log(&admin, "番号を詰める", None, &format!("イベント {} / {} 人の ID が変更", req.event, changed.len()));
    for (id, old, new) in &changed {
        let (tname, _) = st.users.contact(id).unwrap_or_default();
        st.audit.log(&admin, "ID の変更（番号を詰める）", Some(Target { uid: id, id: new, name: &tname }), &format!("{old} → {new}"));
    }
    let list: Vec<_> = changed
        .iter()
        .map(|(id, old, new)| {
            let name = st.users.contact(id).map(|c| c.0).unwrap_or_default();
            json!({ "id": id, "name": name, "old": old, "new": new })
        })
        .collect();
    Ok(Json(json!({ "changed": list })))
}

pub async fn list_events(State(st): State<Arc<AppState>>, _: AdminUser) -> Json<Vec<users::EventView>> {
    Json(st.users.events())
}

#[derive(Deserialize)]
pub struct EventReq {
    /// イベント ID（4 桁。作成時に空なら自動で次の番号）
    #[serde(default)]
    id: String,
    name: String,
}

pub async fn create_event(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Json(req): Json<EventReq>,
) -> ApiResult<Json<users::Event>> {
    let ev = st.users.create_event(&req.id, &req.name)?;
    st.audit.log(&admin, "イベント登録", None, &format!("{} {}", ev.id, ev.name));
    Ok(Json(ev))
}

pub async fn update_event(
    State(st): State<Arc<AppState>>,
    AdminUser(admin): AdminUser,
    Path(id): Path<String>,
    Json(req): Json<EventReq>,
) -> ApiResult<StatusCode> {
    st.users.rename_event(&id, &req.name)?;
    st.audit.log(&admin, "イベント名の変更", None, &format!("{id} {}", req.name.trim()));
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_event(State(st): State<Arc<AppState>>, AdminUser(admin): AdminUser, Path(id): Path<String>) -> ApiResult<StatusCode> {
    st.users.delete_event(&id)?;
    st.audit.log(&admin, "イベント削除", None, &id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct AuditQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
}

/// 操作履歴（新しい順）。q で絞り込み（ID・名前・内部 ID・操作など）
pub async fn audit_search(
    State(st): State<Arc<AppState>>,
    _: AdminUser,
    axum::extract::Query(q): axum::extract::Query<AuditQuery>,
) -> Json<serde_json::Value> {
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    Json(json!({ "entries": st.audit.search(&q.q, limit), "months": st.audit.months() }))
}

/// 操作履歴の CSV（月ごと）をダウンロード
pub async fn audit_csv(State(st): State<Arc<AppState>>, _: AdminUser, Path(file): Path<String>) -> ApiResult<Response> {
    let month = file.strip_suffix(".csv").unwrap_or(&file);
    let path = st.audit.file_of(month).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "その月の操作履歴はありません"))?;
    let body = std::fs::read(&path).map_err(|e| ApiError::bad(e.to_string()))?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"macross_audit_{month}.csv\"")),
        ],
        body,
    )
        .into_response())
}

pub async fn auth_admin(_: AdminUser) -> StatusCode {
    StatusCode::NO_CONTENT
}

pub async fn ws(State(st): State<Arc<AppState>>, jar: CookieJar, ActiveUser(u): ActiveUser, ws: WebSocketUpgrade) -> Response {
    // ActiveUser を通っているので Cookie は必ずある。そのセッションに接続を結びつける（ログアウト・期限切れで切る）
    let session = jar.get(COOKIE).map(|c| crate::sessions::hash(c.value())).unwrap_or_default();
    ws.on_upgrade(move |socket| crate::client::run(st, u, session, socket))
}
