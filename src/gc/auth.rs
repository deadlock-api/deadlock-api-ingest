//! Local Steam session recovery: read the `local.vdf` `ConnectCache` blob and decrypt
//! the refresh-token JWT (AES on Linux/macOS, DPAPI on Windows).
//! The token is a live account credential: in-memory only, never logged/persisted/sent.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine;
use keyvalues_parser::{Value, Vdf};
use tracing::warn;

use super::error::GcError;

/// A recovered Steam session for one account. `refresh_token` is a live credential:
/// in-memory only, never logged/persisted/sent (custom `Debug` keeps it out of logs).
pub(crate) struct AuthContext {
    pub(crate) account_name: String,
    pub(crate) steam_id64: u64,
    pub(crate) refresh_token: String,
}

/// The 32-bit Steam3 account id deadlock-api expects, from a `SteamID64`.
pub(crate) fn account_id_of(steam_id64: u64) -> u32 {
    (steam_id64 & 0xFFFF_FFFF) as u32
}

impl AuthContext {
    /// The 32-bit Steam3 account id deadlock-api expects, not the `SteamID64`.
    pub(crate) fn account_id(&self) -> u32 {
        account_id_of(self.steam_id64)
    }
}

impl core::fmt::Debug for AuthContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AuthContext")
            .field("account_name", &self.account_name)
            .field("steam_id64", &self.steam_id64)
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

/// The `--steam-account` values: when set, only these accounts are used. Unset (or empty)
/// means every remembered account.
static ACCOUNT_FILTER: OnceLock<Vec<String>> = OnceLock::new();

/// Restrict Game Coordinator requests to the given accounts, each an account name, a
/// `SteamID64` or a 32-bit account id. Call once at startup, before any GC work.
pub(crate) fn set_account_filter(accounts: Vec<String>) {
    let accounts = accounts
        .into_iter()
        .map(|a| a.trim().to_lowercase())
        .collect();
    if ACCOUNT_FILTER.set(accounts).is_err() {
        warn!("gc: Steam account filter was already set, ignoring");
    }
}

/// Whether `selector` names the account. `account_name` is already lowercase.
fn selector_matches(selector: &str, steam_id64: u64, account_name: &str) -> bool {
    selector == account_name
        || selector
            .parse::<u64>()
            .is_ok_and(|id| id == steam_id64 || id == u64::from(account_id_of(steam_id64)))
}

/// Drops the accounts `filter` doesn't select, so their saved sessions are never read.
/// A selector that names more than one account (e.g. a numeric login name that is also
/// another account's id) is refused rather than letting it select both.
fn apply_account_filter(
    accounts: Vec<(u64, String)>,
    filter: &[String],
) -> Result<Vec<(u64, String)>, GcError> {
    if filter.is_empty() {
        return Ok(accounts);
    }
    for selector in filter {
        let matches = accounts
            .iter()
            .filter(|(steam_id64, name)| selector_matches(selector, *steam_id64, name))
            .count();
        if matches > 1 {
            return Err(err(format!(
                "--steam-account {selector} matches {matches} Steam accounts on this PC; \
                 use the account's 64-bit Steam ID instead"
            )));
        }
    }
    let selected: Vec<_> = accounts
        .into_iter()
        .filter(|(steam_id64, name)| {
            filter
                .iter()
                .any(|selector| selector_matches(selector, *steam_id64, name))
        })
        .collect();
    if selected.is_empty() {
        return Err(err(format!(
            "no Steam account on this PC matches --steam-account {}",
            filter.join(", ")
        )));
    }
    Ok(selected)
}

fn err(msg: impl Into<String>) -> GcError {
    GcError::AuthUnavailable(msg.into())
}

// Steam's own VDF reader is case-insensitive, and clients really do mix casings (e.g.
// `"Software"` > `"valve"` > `"steam"` in local.vdf), so exact-key lookups miss.
fn child<'a>(value: &'a Value<'a>, key: &str) -> Option<&'a Value<'a>> {
    value
        .get_obj()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))?
        .1
        .first()
}

// The auth file location differs on Windows.
#[cfg(windows)]
fn local_vdf_path(_steam_dir: &Path) -> Result<PathBuf, GcError> {
    dirs::data_local_dir()
        .map(|d| d.join("Steam").join("local.vdf"))
        .ok_or_else(|| err("could not resolve %LOCALAPPDATA%"))
}

// Result-wrapped to match the Windows variant, which can fail resolving %LOCALAPPDATA%.
#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn local_vdf_path(steam_dir: &Path) -> Result<PathBuf, GcError> {
    Ok(steam_dir.join("local.vdf"))
}

fn all_account_ids(steam_dir: &Path) -> Result<Vec<(u64, String)>, GcError> {
    let path = steam_dir.join("config").join("loginusers.vdf");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| err(format!("cannot read loginusers.vdf: {e}")))?;
    let vdf = keyvalues_parser::parse(&text)
        .map(Vdf::from)
        .map_err(|e| err(format!("cannot parse loginusers.vdf: {e}")))?;
    let users = vdf
        .value
        .get_obj()
        .ok_or_else(|| err("loginusers.vdf has no users"))?;

    let mut accounts = Vec::new();
    for (key, entries) in users.iter() {
        let Ok(steam_id64) = key.parse::<u64>() else {
            warn!("skipping loginusers.vdf block with non-numeric key: {key}");
            continue;
        };
        let Some(name) = entries
            .first()
            .and_then(|user| child(user, "AccountName"))
            .and_then(Value::get_str)
        else {
            warn!("skipping loginusers.vdf block {steam_id64} with no AccountName");
            continue;
        };
        accounts.push((steam_id64, name.to_lowercase()));
    }
    Ok(accounts)
}

/// Every remembered Steam account whose refresh token can currently be decrypted.
/// Accounts that are logged out, have "remember me" off, or fail to decrypt are
/// skipped with a warning rather than failing the whole recovery — this is what
/// makes multi-account best-effort (some accounts simply can't do requests).
/// With `--steam-account`, only the selected accounts are considered, and the filter is
/// applied before `local.vdf` is read: other accounts' saved sessions are never touched.
pub(crate) fn recover_all() -> Result<Vec<AuthContext>, GcError> {
    let steam_dir = crate::steam_dir::primary().ok_or_else(|| err("Steam not found"))?;
    let filter = ACCOUNT_FILTER.get().map_or(&[][..], Vec::as_slice);
    let accounts = apply_account_filter(all_account_ids(steam_dir)?, filter)?;
    let local_vdf = local_vdf_path(steam_dir)?;
    let text = std::fs::read_to_string(&local_vdf)
        .map_err(|e| err(format!("cannot read local.vdf: {e}")))?;
    let vdf = keyvalues_parser::parse(&text)
        .map(Vdf::from)
        .map_err(|e| err(format!("cannot parse local.vdf: {e}")))?;

    let mut contexts = Vec::new();
    for (steam_id64, account_name) in accounts {
        let recovered = connect_cache_blob(&vdf, &account_name)
            .and_then(|blob| decrypt_blob(&blob, &account_name))
            .and_then(|jwt| steam_id_from_jwt(&jwt).map(|sub| (jwt, sub)));
        match recovered {
            Ok((refresh_token, sub)) if sub == steam_id64 => contexts.push(AuthContext {
                account_name,
                steam_id64,
                refresh_token,
            }),
            // The ConnectCache lookup is keyed by account name, not steam_id64 - reject a
            // blob whose token identity doesn't match the loginusers.vdf entry it came from.
            Ok(_) => warn!(
                "skipping account {steam_id64}: token identity does not match loginusers.vdf entry"
            ),
            Err(e) => warn!("skipping account {steam_id64}: {e}"),
        }
    }

    if contexts.is_empty() {
        return Err(err("no decryptable Steam account found"));
    }
    Ok(contexts)
}

/// What Steam appends to the account-name CRC32 to form a `ConnectCache` key.
const CONNECT_CACHE_KEY_SUFFIX: &str = "1";

fn connect_cache_blob(vdf: &Vdf, account: &str) -> Result<Vec<u8>, GcError> {
    let cache = ["Software", "Valve", "Steam", "ConnectCache"]
        .into_iter()
        .try_fold(&vdf.value, child)
        .and_then(Value::get_obj)
        .ok_or_else(|| {
            err("local.vdf has no Software/Valve/Steam/ConnectCache section (no remembered Steam login?)")
        })?;

    let crc = crc32fast::hash(account.as_bytes());
    let padded = format!("{crc:08x}");
    // Steam doesn't always zero-pad the CRC: a CRC below 0x10000000 can be stored
    // with fewer than eight digits. That form is matched as the whole key, so it
    // can't hit a longer CRC that merely starts with the same digits.
    let unpadded_key = format!("{crc:x}{CONNECT_CACHE_KEY_SUFFIX}");
    let padded_match = cache.iter().find(|(subkey, _)| {
        subkey
            .get(..padded.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(&padded))
    });
    let hex_value = padded_match
        .or_else(|| {
            cache
                .iter()
                .find(|(subkey, _)| subkey.eq_ignore_ascii_case(&unpadded_key))
        })
        .and_then(|(_, values)| values.first())
        .and_then(Value::get_str)
        .ok_or_else(|| {
            err(format!(
                "no ConnectCache entry for this account among {} in local.vdf \
                 (logged out or 'remember me' off?)",
                cache.len()
            ))
        })?;
    hex::decode(hex_value).map_err(|e| err(format!("invalid ConnectCache hex: {e}")))
}

#[cfg(not(windows))]
fn decrypt_blob(blob: &[u8], account: &str) -> Result<String, GcError> {
    use aes::Aes256;
    use aes::cipher::{
        BlockCipherDecrypt, BlockModeDecrypt, KeyInit, KeyIvInit, block_padding::Pkcs7,
    };
    use sha2::{Digest, Sha256};

    if blob.len() < 32 {
        return Err(err("ConnectCache blob too short"));
    }
    let key = Sha256::digest(account.as_bytes());

    // The first block is the real IV, encrypted with AES-256-ECB.
    let cipher =
        Aes256::new_from_slice(key.as_slice()).map_err(|e| err(format!("aes key error: {e}")))?;
    let mut iv =
        aes::Block::try_from(&blob[0..16]).map_err(|e| err(format!("aes iv error: {e}")))?;
    cipher.decrypt_block(&mut iv);

    let plaintext = cbc::Decryptor::<Aes256>::new_from_slices(key.as_slice(), iv.as_slice())
        .map_err(|e| err(format!("aes iv error: {e}")))?
        .decrypt_padded_vec::<Pkcs7>(&blob[16..])
        .map_err(|e| err(format!("aes decrypt failed: {e}")))?;

    String::from_utf8(plaintext).map_err(|e| err(format!("token is not valid UTF-8: {e}")))
}

#[cfg(windows)]
fn decrypt_blob(blob: &[u8], account: &str) -> Result<String, GcError> {
    // DPAPI with the ASCII account name as the mandatory optional entropy.
    let plaintext =
        windows_dpapi::decrypt_data(blob, windows_dpapi::Scope::User, Some(account.as_bytes()))
            .map_err(|e| err(format!("DPAPI decrypt failed: {e}")))?;
    String::from_utf8(plaintext).map_err(|e| err(format!("token is not valid UTF-8: {e}")))
}

fn steam_id_from_jwt(jwt: &str) -> Result<u64, GcError> {
    let payload = jwt
        .split('.')
        .nth(1)
        .ok_or_else(|| err("token is not a JWT"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| err(format!("cannot decode token payload: {e}")))?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| err(format!("cannot parse token payload: {e}")))?;

    if json.get("iss").and_then(serde_json::Value::as_str) != Some("steam") {
        return Err(err("token issuer is not steam"));
    }
    json.get("sub")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| err("token has no SteamID"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vdf<'_> {
        Vdf::from(keyvalues_parser::parse(text).expect("valid vdf"))
    }

    fn local_vdf(valve: &str, steam: &str, subkey: &str) -> String {
        format!(
            "\"MachineUserConfigStore\" {{ \"Software\" {{ \"{valve}\" {{ \"{steam}\" {{ \
             \"ConnectCache\" {{ \"{subkey}\" \"0a0b\" }} }} }} }} }}"
        )
    }

    fn key_for(account: &str) -> String {
        format!(
            "{:08x}{CONNECT_CACHE_KEY_SUFFIX}",
            crc32fast::hash(account.as_bytes())
        )
    }

    /// Finds an account name whose CRC32 has a leading zero nibble.
    fn account_with_short_crc() -> (String, u32) {
        (0u32..10_000)
            .map(|i| format!("user{i}"))
            .map(|name| {
                let crc = crc32fast::hash(name.as_bytes());
                (name, crc)
            })
            .find(|(_, crc)| *crc < 0x1000_0000)
            .expect("some name hashes below 0x10000000")
    }

    #[test]
    fn connect_cache_lookup_accepts_padded_and_unpadded_crc() {
        let (account, crc) = account_with_short_crc();
        for subkey in [
            format!("{crc:08x}{CONNECT_CACHE_KEY_SUFFIX}"),
            format!("{crc:x}{CONNECT_CACHE_KEY_SUFFIX}"),
            format!("{crc:X}{CONNECT_CACHE_KEY_SUFFIX}"),
        ] {
            let text = local_vdf("Valve", "Steam", &subkey);
            assert_eq!(
                connect_cache_blob(&parse(&text), &account).ok(),
                Some(vec![0x0a, 0x0b]),
                "{subkey}"
            );
        }
    }

    #[test]
    fn connect_cache_unpadded_lookup_rejects_longer_crc_with_same_prefix() {
        let (account, crc) = account_with_short_crc();
        // An 8-digit CRC that starts with the unpadded digits (e.g. 123abcd -> 123abcd5).
        let subkey = format!("{crc:x}5{CONNECT_CACHE_KEY_SUFFIX}");
        let text = local_vdf("Valve", "Steam", &subkey);
        let e = connect_cache_blob(&parse(&text), &account).unwrap_err();
        assert!(e.to_string().contains("no ConnectCache entry"), "{e}");
    }

    #[test]
    fn connect_cache_lookup_ignores_key_case() {
        for (valve, steam) in [("Valve", "Steam"), ("valve", "steam"), ("VALVE", "sTeAm")] {
            let text = local_vdf(valve, steam, &key_for("someuser"));
            let blob = connect_cache_blob(&parse(&text), "someuser");
            assert_eq!(blob.ok(), Some(vec![0x0a, 0x0b]), "{valve}/{steam}");
        }
    }

    #[test]
    fn connect_cache_lookup_ignores_hex_case() {
        let text = local_vdf("valve", "steam", &key_for("someuser").to_uppercase());
        assert_eq!(
            connect_cache_blob(&parse(&text), "someuser").ok(),
            Some(vec![0x0a, 0x0b])
        );
    }

    fn accounts() -> Vec<(u64, String)> {
        vec![
            (76561197960287930, "main".to_string()),
            (76561198000000000, "family".to_string()),
        ]
    }

    #[test]
    fn account_filter_empty_keeps_all() {
        assert_eq!(apply_account_filter(accounts(), &[]).unwrap(), accounts());
    }

    #[test]
    fn account_filter_matches_name_steam_id64_and_account_id() {
        for f in ["main", "76561197960287930", "22202"] {
            let kept = apply_account_filter(accounts(), &[f.to_string()]).unwrap();
            assert_eq!(kept, vec![(76561197960287930, "main".to_string())], "{f}");
        }
    }

    #[test]
    fn account_filter_refuses_selector_naming_two_accounts() {
        // "22202" is one account's login name and the other's account id.
        let accounts = vec![
            (76561197960287930, "someone".to_string()),
            (76561198000000000, "22202".to_string()),
        ];
        let e = apply_account_filter(accounts.clone(), &["22202".to_string()]).unwrap_err();
        assert!(e.to_string().contains("matches 2 Steam accounts"), "{e}");
        // The 64-bit Steam ID still picks exactly one.
        let kept = apply_account_filter(accounts, &["76561197960287930".to_string()]).unwrap();
        assert_eq!(kept, vec![(76561197960287930, "someone".to_string())]);
    }

    #[test]
    fn account_filter_without_match_is_an_error() {
        let e = apply_account_filter(accounts(), &["nobody".to_string()]).unwrap_err();
        assert!(e.to_string().contains("--steam-account"), "{e}");
    }

    #[test]
    fn connect_cache_lookup_misses_other_account() {
        let text = local_vdf("Valve", "Steam", &key_for("someoneelse"));
        let e = connect_cache_blob(&parse(&text), "someuser").unwrap_err();
        assert!(e.to_string().contains("no ConnectCache entry"), "{e}");
    }
}
