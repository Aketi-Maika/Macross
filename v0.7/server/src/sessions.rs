// SPDX-License-Identifier: CPAL-1.0
//! ログインセッション（data/sessions.json に保存。サーバを再起動してもログインしたまま）
//!
//! ファイルにはトークンそのものではなく SHA-256 のハッシュだけを書く
//! （ファイルを読まれても、そのままではログインに使えない）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    user: String,
    /// 期限（UNIX 秒）
    expires: i64,
}

pub struct Sessions {
    path: PathBuf,
    ttl_secs: i64,
    inner: Mutex<HashMap<String, Entry>>,
}

/// トークンの SHA-256（16 進）。無線の接続をセッションに結びつけるのにも使う
pub fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Sessions {
    pub fn open(path: PathBuf, days: u32) -> Self {
        let mut map: HashMap<String, Entry> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let t = now();
        map.retain(|_, e| e.expires > t);
        let s = Self { path, ttl_secs: i64::from(days.max(1)) * 86_400, inner: Mutex::new(map) };
        let n = s.inner.lock().unwrap().len();
        if n > 0 {
            tracing::info!("ログインセッションを {n} 件読み込みました");
        }
        s.save(&s.inner.lock().unwrap());
        s
    }

    /// Cookie の Max-Age（秒）
    pub fn ttl_secs(&self) -> i64 {
        self.ttl_secs
    }

    pub fn insert(&self, token: &str, user: &str) {
        let mut m = self.inner.lock().unwrap();
        let t = now();
        m.retain(|_, e| e.expires > t);
        m.insert(hash(token), Entry { user: user.into(), expires: t + self.ttl_secs });
        self.save(&m);
    }

    /// トークンのユーザ ID（期限切れ・不明なら None）
    pub fn get(&self, token: &str) -> Option<String> {
        let m = self.inner.lock().unwrap();
        m.get(&hash(token)).filter(|e| e.expires > now()).map(|e| e.user.clone())
    }

    /// 残りが半分を切っていたら期限を延ばす（延ばしたら true。呼び出し側で Cookie も出し直す）
    pub fn touch(&self, token: &str) -> bool {
        let mut m = self.inner.lock().unwrap();
        let t = now();
        let ttl = self.ttl_secs;
        let Some(e) = m.get_mut(&hash(token)) else { return false };
        if e.expires <= t || e.expires - t > ttl / 2 {
            return false;
        }
        e.expires = t + ttl;
        self.save(&m);
        true
    }

    pub fn remove(&self, token: &str) {
        let mut m = self.inner.lock().unwrap();
        if m.remove(&hash(token)).is_some() {
            self.save(&m);
        }
    }

    /// ID の形式を変えたときに、セッションのユーザ ID を付け替える（旧 ID → 新 ID）
    pub fn rekey(&self, map: &[(String, String)]) {
        if map.is_empty() {
            return;
        }
        let mut m = self.inner.lock().unwrap();
        for e in m.values_mut() {
            if let Some((_, new)) = map.iter().find(|(old, _)| *old == e.user) {
                e.user = new.clone();
            }
        }
        self.save(&m);
    }

    /// そのユーザのセッションをすべて破棄（無効化・パスワードリセット時）
    pub fn remove_user(&self, user: &str) {
        self.remove_user_except(user, None);
    }

    /// そのユーザのセッションを、keep（トークンのハッシュ）以外すべて破棄（本人のパスワード変更時。v0.7）
    pub fn remove_user_except(&self, user: &str, keep: Option<&str>) {
        let mut m = self.inner.lock().unwrap();
        let before = m.len();
        m.retain(|k, e| e.user != user || keep == Some(k.as_str()));
        if m.len() != before {
            self.save(&m);
        }
    }

    /// トークンのハッシュからユーザ ID（期限切れ・不明なら None）。無線の接続中の確認に使う（v0.7）
    pub fn user_of_hash(&self, token_hash: &str) -> Option<String> {
        let m = self.inner.lock().unwrap();
        m.get(token_hash).filter(|e| e.expires > now()).map(|e| e.user.clone())
    }

    /// トークンのハッシュで期限を延ばす（無線を使っている間はログインを切らない。半分を切っていたときだけ）
    pub fn touch_hash(&self, token_hash: &str) {
        let mut m = self.inner.lock().unwrap();
        let t = now();
        let ttl = self.ttl_secs;
        let Some(e) = m.get_mut(token_hash) else { return };
        if e.expires <= t || e.expires - t > ttl / 2 {
            return;
        }
        e.expires = t + ttl;
        self.save(&m);
    }

    fn save(&self, m: &HashMap<String, Entry>) {
        let result = serde_json::to_vec(m).map_err(anyhow::Error::from).and_then(|bytes| {
            let tmp = self.path.with_extension("tmp");
            std::fs::write(&tmp, bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        });
        if let Err(e) = result {
            tracing::warn!("{} を保存できません: {e:#}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sessions() -> (Sessions, PathBuf) {
        let path = std::env::temp_dir().join(format!("macross-sessions-{}-{}.json", std::process::id(), crate::users::random_token(6)));
        (Sessions::open(path.clone(), 30), path)
    }

    #[test]
    fn remove_user_except_keeps_only_that_token() {
        let (s, path) = temp_sessions();
        s.insert("tok-a", "u1");
        s.insert("tok-b", "u1");
        s.insert("tok-c", "u2");
        s.remove_user_except("u1", Some(&hash("tok-a")));
        assert_eq!(s.get("tok-a").as_deref(), Some("u1"));
        assert_eq!(s.get("tok-b"), None);
        assert_eq!(s.get("tok-c").as_deref(), Some("u2"));
        assert_eq!(s.user_of_hash(&hash("tok-a")).as_deref(), Some("u1"));
        s.remove_user("u1");
        assert_eq!(s.get("tok-a"), None);
        assert_eq!(s.user_of_hash(&hash("tok-a")), None);
        let _ = std::fs::remove_file(path);
    }
}
