//! The deadlock-api reads this subsystem makes: the global to-fetch list, which matches
//! are already known, and the stored activity of the user's friends. Salts are posted via [`crate::utils::Salts::ingest`]. Blocking
//! `ureq`, matching the rest of the crate; called from `spawn_blocking` inside the async pass.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tracing::warn;
use ureq::http::header::{COOKIE, SET_COOKIE};
use ureq::http::{HeaderMap, Response};

use super::error::GcError;

const TO_FETCH_URL: &str = "https://api.deadlock-api.com/v1/matches/to-fetch";
const TO_FETCH_RELEASE_URL: &str = "https://api.deadlock-api.com/v1/matches/to-fetch/release";
const CLAIM_COOKIE: &str = "to_fetch_claim";
const STORED_SALTS_URL: &str = "https://api.deadlock-api.com/v1/matches/salts/stored";
const METADATA_URL: &str = "https://api.deadlock-api.com/v1/matches/metadata";
const MATCH_IDS_CHUNK: usize = 100;
const PLAYERS_STEAM_URL: &str = "https://api.deadlock-api.com/v1/players/steam";
const PLAYERS_STEAM_CHUNK: usize = 1000;

use crate::utils::http_client as client;

/// Send `req` and parse its JSON body; `what` names the endpoint in errors. deadlock-api
/// answers 404 for queries that match nothing, so that reads as an empty `T`.
fn get_json<T: DeserializeOwned + Default>(
    req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    what: &str,
) -> Result<T, GcError> {
    match req.call() {
        Ok(mut resp) => read_json(&mut resp, what),
        Err(ureq::Error::StatusCode(404)) => Ok(T::default()),
        Err(e) => Err(GcError::Api(format!("{what} request failed: {e}"))),
    }
}

fn read_json<T: DeserializeOwned>(
    resp: &mut Response<ureq::Body>,
    what: &str,
) -> Result<T, GcError> {
    resp.body_mut()
        .read_json()
        .map_err(|e| GcError::Api(format!("invalid {what} response: {e}")))
}

fn join_ids(ids: &[impl ToString]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The `to_fetch_claim` cookie of the last to-fetch list. deadlock-api hides a list's
/// matches from other workers for 15 min; sending the cookie back hands them back early.
static CLAIM: Mutex<Option<String>> = Mutex::new(None);

fn held_claim() -> MutexGuard<'static, Option<String>> {
    CLAIM.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The value of a `to_fetch_claim` `Set-Cookie` header, if `header` is one. An empty
/// value is the server clearing the cookie.
fn parse_claim(header: &str) -> Option<&str> {
    let pair = header.split(';').next()?;
    let (name, value) = pair.split_once('=')?;
    let value = value.trim();
    (name.trim() == CLAIM_COOKIE && !value.is_empty()).then_some(value)
}

fn claim_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(parse_claim)
        .map(str::to_owned)
}

/// The global "missing salts" list. Best-effort: any HTTP/parse failure is an error the
/// caller logs and treats as "nothing to do this pass". Sends the previous list's claim
/// cookie, so the server releases that list before claiming this one.
pub(crate) fn to_fetch() -> Result<Vec<u64>, GcError> {
    let mut req = client().get(TO_FETCH_URL);
    let held = held_claim().clone();
    if let Some(claim) = held {
        req = req.header(COOKIE, format!("{CLAIM_COOKIE}={claim}"));
    }
    let mut resp = match req.call() {
        Ok(resp) => resp,
        // Nothing to fetch, so nothing claimed.
        Err(ureq::Error::StatusCode(404)) => {
            *held_claim() = None;
            return Ok(Vec::new());
        }
        // Keep the held claim: releasing it later is harmless even if the server got this.
        Err(e) => return Err(GcError::Api(format!("to-fetch request failed: {e}"))),
    };
    *held_claim() = claim_from_headers(resp.headers());
    read_json(&mut resp, "to-fetch")
}

/// Release the matches the last to-fetch list claimed, once this worker won't fetch any
/// more of them. Best-effort: a failure is only logged and the claim expires on its own.
pub(crate) fn release_to_fetch() {
    let Some(claim) = held_claim().take() else {
        return;
    };
    let req = client()
        .post(TO_FETCH_RELEASE_URL)
        .header(COOKIE, format!("{CLAIM_COOKIE}={claim}"));
    if let Err(e) = req.send_empty() {
        warn!("gc: to-fetch release failed: {e}");
    }
}

/// Check stored salts without fetching from Steam or queueing missing matches.
pub(crate) fn known_match_ids(match_ids: &[u64]) -> Result<HashSet<u64>, GcError> {
    stored_match_ids(STORED_SALTS_URL, match_ids)
}

fn stored_match_ids(url: &str, match_ids: &[u64]) -> Result<HashSet<u64>, GcError> {
    let mut known = HashSet::new();
    for chunk in match_ids.chunks(MATCH_IDS_CHUNK) {
        // No matches is a successful empty array. A 404 is a failed lookup.
        let mut resp = client()
            .get(url)
            .query("match_ids", join_ids(chunk))
            .call()
            .map_err(|e| GcError::Api(format!("stored salts request failed: {e}")))?;
        let stored: Vec<u64> = read_json(&mut resp, "stored salts")?;
        known.extend(stored);
    }
    Ok(known)
}

/// Ask for background recovery before starting the slow per-match Steam requests.
/// Only unknown salts need a bulk metadata request, which shares the stats budget.
pub(crate) fn prepare_own_history(ids: Vec<u64>) -> Result<(HashSet<u64>, Vec<u64>), GcError> {
    let known = known_match_ids(&ids)?;
    let missing = queue_unknown(METADATA_URL, ids, &known);
    Ok((known, missing))
}

fn queue_unknown(url: &str, mut ids: Vec<u64>, known: &HashSet<u64>) -> Vec<u64> {
    ids.retain(|id| !known.contains(id));
    if let Err(e) = queue_missing(url, &ids) {
        warn!("gc: {e}. Continuing with Steam recovery.");
    }
    ids
}

fn queue_missing(url: &str, ids: &[u64]) -> Result<(), GcError> {
    for chunk in ids.chunks(MATCH_IDS_CHUNK) {
        // The API schedules unknown ids before querying metadata. A batch with
        // no metadata returns 404 even though the queue request was accepted.
        match client().get(url).query("match_ids", join_ids(chunk)).call() {
            Ok(_) | Err(ureq::Error::StatusCode(404)) => {}
            Err(e) => {
                return Err(GcError::Api(format!(
                    "could not queue all missing matches: {e}"
                )));
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct SteamProfileRow {
    account_id: u32,
    #[serde(default)]
    matches_played_last_30d: Option<u64>,
}

/// Of `account_ids`, the ones deadlock-api has seen play Deadlock in the last 30 days.
pub(crate) fn recent_players(account_ids: &[u32]) -> Result<HashSet<u32>, GcError> {
    let mut players = HashSet::new();
    for chunk in account_ids.chunks(PLAYERS_STEAM_CHUNK) {
        let req = client()
            .get(PLAYERS_STEAM_URL)
            .query("account_ids", join_ids(chunk));
        let rows: Vec<SteamProfileRow> = get_json(req, "players/steam")?;
        players.extend(
            rows.into_iter()
                .filter(|r| r.matches_played_last_30d.is_some_and(|n| n > 0))
                .map(|r| r.account_id),
        );
    }
    Ok(players)
}

#[derive(Deserialize)]
pub(crate) struct HistoryRow {
    pub(crate) match_id: u64,
    pub(crate) start_time: u32,
    #[serde(default)]
    pub(crate) match_duration_s: u32,
}

/// The match history deadlock-api has stored for `account_id`, newest first. Without
/// `force_refetch` this is a plain database read for accounts that aren't bot friends.
pub(crate) fn stored_match_history(account_id: u32) -> Result<Vec<HistoryRow>, GcError> {
    let url = format!("https://api.deadlock-api.com/v1/players/{account_id}/match-history");
    get_json(client().get(url), "match-history")
}

#[cfg(test)]
mod tests {
    use super::*;

    use ureq::http::HeaderValue;

    use crate::utils::tests::serve;

    #[test]
    fn queues_only_missing_ids_without_metadata_options() {
        let (url, requests) = serve(&[(404, "No matches found")]);
        let missing = queue_unknown(&url, vec![5, 4, 3], &HashSet::from([4]));
        assert_eq!(missing, [5, 3]);
        assert_eq!(
            requests.try_recv().unwrap().replace("%2C", ","),
            "GET /?match_ids=5,3 HTTP/1.1"
        );
        assert!(queue_unknown(&url, vec![4], &HashSet::from([4])).is_empty());
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn empty_metadata_continues_but_rate_limit_leaves_all_ids_for_steam() {
        let (url, requests) = serve(&[(404, ""), (429, "")]);
        let ids: Vec<_> = (1..=201).rev().collect();
        assert_eq!(queue_unknown(&url, ids.clone(), &HashSet::new()), ids);
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    fn stored_salts_combines_batches_and_skips_missing_ids() {
        let (url, _) = serve(&[(200, "[1,100]"), (200, "[101]")]);
        let ids: Vec<_> = (1..=101).collect();
        assert_eq!(
            stored_match_ids(&url, &ids).unwrap(),
            HashSet::from([1, 100, 101])
        );
    }

    #[test]
    fn stored_salts_distinguishes_empty_results_from_failed_lookups() {
        let (url, _) = serve(&[(200, "[]"), (404, ""), (429, "")]);
        assert!(stored_match_ids(&url, &[1]).unwrap().is_empty());
        assert!(stored_match_ids(&url, &[1]).is_err());
        assert!(stored_match_ids(&url, &[1]).is_err());
    }

    #[test]
    fn parses_claim_cookie_value() {
        let header = "to_fetch_claim=0b6f9c1e-2d4a-4c1b-9a51-6f3e8d2c7b10; Path=/v1/matches/to-fetch; Max-Age=900; HttpOnly; Secure; SameSite=Strict";
        assert_eq!(
            parse_claim(header),
            Some("0b6f9c1e-2d4a-4c1b-9a51-6f3e8d2c7b10")
        );
        assert_eq!(parse_claim("to_fetch_claim=abc"), Some("abc"));
    }

    #[test]
    fn ignores_other_and_cleared_cookies() {
        assert_eq!(parse_claim("session=abc; Path=/"), None);
        assert_eq!(parse_claim("to_fetch_claim_old=abc"), None);
        assert_eq!(parse_claim("to_fetch_claim=; Max-Age=0"), None);
        assert_eq!(parse_claim("garbage"), None);
    }

    #[test]
    fn finds_claim_among_several_set_cookies() {
        let mut headers = HeaderMap::new();
        headers.append(SET_COOKIE, HeaderValue::from_static("other=1; Path=/"));
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("to_fetch_claim=abc; Max-Age=900"),
        );
        assert_eq!(claim_from_headers(&headers).as_deref(), Some("abc"));
        assert_eq!(claim_from_headers(&HeaderMap::new()), None);
    }
}
