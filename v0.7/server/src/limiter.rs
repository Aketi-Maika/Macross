// SPDX-License-Identifier: CPAL-1.0
//! ログインの試行制限（v0.7）
//!
//! - 送信元 IP ごと: 失敗が 5 分で 10 回を超えたら止める
//! - アカウント（ログイン ID）ごと: 5 回続けて失敗したら 1 分止める。その後は失敗のたびに倍（最大 15 分）。成功で戻す
//! - ゲストの自動発行: 送信元 IP ごとに 10 分で 5 件まで
//!
//! 止めている間は Argon2 の計算をせずに断る（総当たりで CPU・メモリを使わせない）。
//! 記録はメモリ上だけ（サーバを再起動すると消える）。件数には上限があり、古いものから捨てる。
//! 時刻は引数で受け取る（単体テストで時間を進められるように）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const IP_WINDOW: Duration = Duration::from_secs(5 * 60);
const IP_MAX_FAILURES: usize = 10;
const ACCOUNT_FREE_FAILURES: u32 = 5;
const ACCOUNT_LOCK_BASE: Duration = Duration::from_secs(60);
const ACCOUNT_LOCK_MAX: Duration = Duration::from_secs(15 * 60);
const GUEST_WINDOW: Duration = Duration::from_secs(10 * 60);
const GUEST_MAX: usize = 5;
/// それぞれの表に持つ件数の上限（超えたら古いものから捨てる）
const MAX_ENTRIES: usize = 10_000;

#[derive(Default)]
struct Account {
    /// 続けて失敗した回数
    failures: u32,
    /// この時刻まで止める
    locked_until: Option<Instant>,
    last: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    /// IP → 失敗した時刻（窓の中のものだけ）
    ip_failures: HashMap<String, Vec<Instant>>,
    accounts: HashMap<String, Account>,
    /// IP → ゲストを発行した時刻
    guests: HashMap<String, Vec<Instant>>,
}

#[derive(Default)]
pub struct Limiter {
    inner: Mutex<Inner>,
}

/// ログイン ID の表記ゆれ（区切り・大文字小文字・前後の空白）をならす
pub fn account_key(login_id: &str) -> String {
    login_id
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '－' | 'ー'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// 窓から外れた時刻を捨て、窓の中の件数を返す
fn prune(times: &mut Vec<Instant>, window: Duration, now: Instant) -> usize {
    times.retain(|t| now.saturating_duration_since(*t) < window);
    times.len()
}

/// 窓の中で最も古い記録が窓から外れるまでの時間
fn wait_for(times: &[Instant], window: Duration, now: Instant) -> Duration {
    times
        .iter()
        .min()
        .map(|t| window.saturating_sub(now.saturating_duration_since(*t)))
        .unwrap_or_default()
        .max(Duration::from_secs(1))
}

/// 表が大きくなりすぎたら、空になった記録と最も古い記録から捨てる
fn cap_times(map: &mut HashMap<String, Vec<Instant>>, window: Duration, now: Instant) {
    if map.len() < MAX_ENTRIES {
        return;
    }
    map.retain(|_, v| prune(v, window, now) > 0);
    while map.len() >= MAX_ENTRIES {
        let Some(oldest) = map.iter().min_by_key(|(_, v)| v.iter().max().copied()).map(|(k, _)| k.clone()) else { break };
        map.remove(&oldest);
    }
}

impl Limiter {
    /// ログインを試してよいか。止めているなら、あと何秒待てばよいかを返す
    pub fn check_login(&self, ip: &str, account: &str, now: Instant) -> Result<(), Duration> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(times) = inner.ip_failures.get_mut(ip) {
            if prune(times, IP_WINDOW, now) >= IP_MAX_FAILURES {
                return Err(wait_for(times, IP_WINDOW, now));
            }
        }
        if let Some(a) = inner.accounts.get(account) {
            if let Some(until) = a.locked_until {
                if until > now {
                    return Err((until - now).max(Duration::from_secs(1)));
                }
            }
        }
        Ok(())
    }

    /// ログインに失敗した
    pub fn login_failed(&self, ip: &str, account: &str, now: Instant) {
        let mut inner = self.inner.lock().unwrap();
        cap_times(&mut inner.ip_failures, IP_WINDOW, now);
        inner.ip_failures.entry(ip.to_string()).or_default().push(now);

        if inner.accounts.len() >= MAX_ENTRIES && !inner.accounts.contains_key(account) {
            // 止めていない記録から、最も古いものを捨てる
            inner.accounts.retain(|_, a| a.locked_until.is_some_and(|u| u > now));
            if inner.accounts.len() >= MAX_ENTRIES {
                if let Some(k) = inner.accounts.iter().min_by_key(|(_, a)| a.last).map(|(k, _)| k.clone()) {
                    inner.accounts.remove(&k);
                }
            }
        }
        let a = inner.accounts.entry(account.to_string()).or_default();
        a.failures += 1;
        a.last = Some(now);
        if a.failures >= ACCOUNT_FREE_FAILURES {
            // 5 回目で 1 分、6 回目で 2 分、7 回目で 4 分 … 最大 15 分
            let doublings = (a.failures - ACCOUNT_FREE_FAILURES).min(16);
            let lock = ACCOUNT_LOCK_BASE.saturating_mul(1u32 << doublings).min(ACCOUNT_LOCK_MAX);
            a.locked_until = Some(now + lock);
        }
    }

    /// ログインに成功した（そのアカウントの失敗の記録を消す）
    pub fn login_succeeded(&self, account: &str) {
        self.inner.lock().unwrap().accounts.remove(account);
    }

    /// ゲストを発行してよいか（よければ記録する）
    pub fn check_guest(&self, ip: &str, now: Instant) -> Result<(), Duration> {
        let mut inner = self.inner.lock().unwrap();
        cap_times(&mut inner.guests, GUEST_WINDOW, now);
        let times = inner.guests.entry(ip.to_string()).or_default();
        if prune(times, GUEST_WINDOW, now) >= GUEST_MAX {
            return Err(wait_for(times, GUEST_WINDOW, now));
        }
        times.push(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_is_limited_after_10_failures_and_released_after_window() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..IP_MAX_FAILURES {
            assert!(l.check_login("1.2.3.4", &format!("user{i}"), t0).is_ok());
            l.login_failed("1.2.3.4", &format!("user{i}"), t0);
        }
        // 別のアカウントでも、同じ IP からは止める
        let wait = l.check_login("1.2.3.4", "other", t0).unwrap_err();
        assert!(wait > Duration::from_secs(250) && wait <= IP_WINDOW);
        // 別の IP は止めない
        assert!(l.check_login("5.6.7.8", "other", t0).is_ok());
        // 5 分たてば戻る
        assert!(l.check_login("1.2.3.4", "other", t0 + IP_WINDOW).is_ok());
    }

    #[test]
    fn account_lock_doubles_and_is_capped() {
        let l = Limiter::default();
        let mut t = Instant::now();
        // 4 回までは止めない（IP は毎回変える）
        for i in 0..4 {
            l.login_failed(&format!("10.0.0.{i}"), "0001", t);
            assert!(l.check_login("10.0.1.1", "0001", t).is_ok());
        }
        // 5 回目で 1 分
        l.login_failed("10.0.0.5", "0001", t);
        assert_eq!(l.check_login("10.0.1.1", "0001", t).unwrap_err(), Duration::from_secs(60));
        // 6 回目で 2 分、7 回目で 4 分 … 最大 15 分
        let mut expect = [120, 240, 480, 900, 900].into_iter();
        for i in 6..11 {
            t += Duration::from_secs(16 * 60);
            l.login_failed(&format!("10.0.0.{i}"), "0001", t);
            assert_eq!(l.check_login("10.0.1.1", "0001", t).unwrap_err().as_secs(), expect.next().unwrap());
        }
        // 成功すると戻る
        l.login_succeeded("0001");
        assert!(l.check_login("10.0.1.1", "0001", t).is_ok());
    }

    #[test]
    fn guests_per_ip() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for _ in 0..GUEST_MAX {
            assert!(l.check_guest("1.1.1.1", t0).is_ok());
        }
        assert!(l.check_guest("1.1.1.1", t0).is_err());
        assert!(l.check_guest("2.2.2.2", t0).is_ok());
        assert!(l.check_guest("1.1.1.1", t0 + GUEST_WINDOW).is_ok());
    }

    #[test]
    fn tables_are_capped() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..(MAX_ENTRIES + 50) {
            l.login_failed(&format!("ip{i}"), &format!("acc{i}"), t0);
        }
        let inner = l.inner.lock().unwrap();
        assert!(inner.ip_failures.len() <= MAX_ENTRIES);
        assert!(inner.accounts.len() <= MAX_ENTRIES);
    }

    #[test]
    fn account_key_normalizes() {
        assert_eq!(account_key(" 0000-0012 "), "00000012");
        assert_eq!(account_key("A1B2c3d400000005"), "a1b2c3d400000005");
    }
}
