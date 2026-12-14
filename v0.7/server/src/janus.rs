// SPDX-License-Identifier: CPAL-1.0
//! Janus Gateway HTTP API クライアント（AudioBridge プラグイン用）

use anyhow::{anyhow, bail};
use serde_json::{json, Value};
use std::time::Duration;

pub const PLUGIN: &str = "janus.plugin.audiobridge";
/// JANUS_AUDIOBRIDGE_ERROR_NO_SUCH_ROOM
pub const ERR_NO_SUCH_ROOM: u64 = 485;
/// JANUS_AUDIOBRIDGE_ERROR_ROOM_EXISTS
pub const ERR_ROOM_EXISTS: u64 = 486;

#[derive(Clone)]
pub struct Janus {
    http: reqwest::Client,
    base: String,
}

pub fn transaction() -> String {
    crate::users::random_token(12)
}

impl Janus {
    pub fn new(base: &str) -> Self {
        Self { http: reqwest::Client::new(), base: base.trim_end_matches('/').to_string() }
    }

    async fn post(&self, url: &str, mut body: Value) -> anyhow::Result<Value> {
        if body.get("transaction").is_none() {
            body["transaction"] = Value::String(transaction());
        }
        let v: Value = self
            .http
            .post(url)
            .timeout(Duration::from_secs(10))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if v["janus"] == "error" {
            bail!("Janus エラー: {}", v["error"]["reason"].as_str().unwrap_or("不明"));
        }
        Ok(v)
    }

    pub async fn create_session(&self) -> anyhow::Result<u64> {
        let v = self.post(&self.base, json!({ "janus": "create" })).await?;
        v["data"]["id"].as_u64().ok_or_else(|| anyhow!("Janus セッション ID を取得できません"))
    }

    pub async fn attach(&self, session: u64) -> anyhow::Result<u64> {
        let url = format!("{}/{}", self.base, session);
        let v = self.post(&url, json!({ "janus": "attach", "plugin": PLUGIN })).await?;
        v["data"]["id"].as_u64().ok_or_else(|| anyhow!("Janus ハンドル ID を取得できません"))
    }

    /// プラグインへのメッセージ。非同期リクエスト（join / configure）は "ack" が返り、
    /// 結果は poll() のイベントとして同じ transaction で届く
    pub async fn message(
        &self,
        session: u64,
        handle: u64,
        body: Value,
        jsep: Option<Value>,
        transaction: &str,
    ) -> anyhow::Result<Value> {
        let url = format!("{}/{}/{}", self.base, session, handle);
        let mut req = json!({ "janus": "message", "body": body, "transaction": transaction });
        if let Some(j) = jsep {
            req["jsep"] = j;
        }
        self.post(&url, req).await
    }

    pub async fn detach(&self, session: u64, handle: u64) -> anyhow::Result<()> {
        let url = format!("{}/{}/{}", self.base, session, handle);
        self.post(&url, json!({ "janus": "detach" })).await.map(|_| ())
    }

    /// 同期リクエスト（create / destroy / play_file など）を使い捨てのセッションで送り、
    /// プラグインの応答（plugindata.data）を返す
    pub async fn request(&self, body: Value) -> anyhow::Result<Value> {
        let session = self.create_session().await?;
        let result = async {
            let handle = self.attach(session).await?;
            let v = self.message(session, handle, body, None, &transaction()).await?;
            Ok::<_, anyhow::Error>(v["plugindata"]["data"].clone())
        }
        .await;
        let _ = self.destroy(session).await;
        result
    }

    /// AudioBridge のルームが無ければ作る（Janus 再起動後もここで復元される）
    pub async fn ensure_room(&self, room: u64, description: &str, sampling_rate: u32) -> anyhow::Result<()> {
        // 先に存在を確認する（create を重ねると Janus のログに "already exists" エラーが出るため）
        let e = self.request(json!({ "request": "exists", "room": room })).await?;
        if e["exists"].as_bool() == Some(true) {
            return Ok(());
        }
        let d = self
            .request(json!({
                "request": "create",
                "room": room,
                "description": description,
                "sampling_rate": sampling_rate,
                "permanent": false,
                "record": false,
                // 音声を WebSocket で運ぶとき、Macross サーバは plain RTP の参加者として入る。
                // 既定（false）だと join が "Plain RTP participants not allowed in this room" で拒否される。
                // WebRTC で参加する人には影響しない
                "allow_rtp_participants": true,
            }))
            .await?;
        match d["error_code"].as_u64() {
            None | Some(ERR_ROOM_EXISTS) => Ok(()),
            Some(code) => bail!("ルーム {room} を作成できません ({code}): {}", d["error"].as_str().unwrap_or("")),
        }
    }

    pub async fn destroy_room(&self, room: u64) -> anyhow::Result<()> {
        let d = self.request(json!({ "request": "destroy", "room": room, "permanent": false })).await?;
        match d["error_code"].as_u64() {
            None | Some(ERR_NO_SUCH_ROOM) => Ok(()),
            Some(code) => bail!("ルーム {room} を削除できません ({code}): {}", d["error"].as_str().unwrap_or("")),
        }
    }

    /// Ogg Opus ファイルをルームに流す（TTS）。ファイルは Janus コンテナから同じパスで読める場所に置く
    pub async fn play_file(&self, room: u64, path: &str) -> anyhow::Result<()> {
        let d = self.request(json!({ "request": "play_file", "room": room, "filename": path })).await?;
        if let Some(code) = d["error_code"].as_u64() {
            bail!("読み上げを再生できません ({code}): {}", d["error"].as_str().unwrap_or(""));
        }
        Ok(())
    }

    pub async fn keepalive(&self, session: u64) -> anyhow::Result<()> {
        let url = format!("{}/{}", self.base, session);
        self.post(&url, json!({ "janus": "keepalive" })).await.map(|_| ())
    }

    pub async fn destroy(&self, session: u64) -> anyhow::Result<()> {
        let url = format!("{}/{}", self.base, session);
        self.post(&url, json!({ "janus": "destroy" })).await.map(|_| ())
    }

    /// ロングポーリング（最大 30 秒待つ）
    pub async fn poll(&self, session: u64) -> anyhow::Result<Vec<Value>> {
        let url = format!("{}/{}?maxev=5", self.base, session);
        let v: Value = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(45))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        match v {
            Value::Array(a) => Ok(a),
            other => {
                if other["janus"] == "error" {
                    bail!("Janus エラー: {}", other["error"]["reason"].as_str().unwrap_or("不明"));
                }
                Ok(vec![other])
            }
        }
    }
}
