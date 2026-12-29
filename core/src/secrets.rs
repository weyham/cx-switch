//! 受控 API Key 本地存储（与 `config.json` 物理分离）。
//!
//! 安全模型：
//! - Windows：复用系统 DPAPI（`CryptProtectData` / `CryptUnprotectData`），绑定当前用户，
//!   附加可选熵值 `"halcyon-api-key-v1"`，密文编码为 `dpapi:<hex>`；
//! - Unix（macOS / Linux）：独立 `secrets.json` 文件，父目录 `0700`、文件 `0600` 权限收敛，
//!   编码为 `local-file:<value>`（避免未签名便携版反复触发 Keychain 授权弹窗）；
//! - 绝不 derive 输出明文的 `Debug`，绝不进日志、`/health`、导出 JSON 或前端响应；
//! - 对外仅暴露已配置状态与掩码（如 `sk-...a1b2`）。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_SECRETS_NAME: &str = "secrets.json";
const DPAPI_PREFIX: &str = "dpapi:";
const LOCAL_FILE_PREFIX: &str = "local-file:";
#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"halcyon-api-key-v1";

/// 对外暴露的 API Key 状态（不含任何明文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyStatus {
    pub configured: bool,
    pub mask: Option<String>,
    pub storage: &'static str,
}

/// 生成不可逆掩码，如 `sk-...a1b2`；过短密钥统一返回 `***`。
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    let prefix: String = if trimmed.starts_with("sk-") && chars.len() > 10 {
        "sk-".to_string()
    } else {
        chars[..2].iter().collect()
    };
    format!("{prefix}...{suffix}")
}

/// 返回当前平台的存储后端标识。
pub fn storage_backend_name() -> &'static str {
    #[cfg(windows)]
    {
        "dpapi"
    }
    #[cfg(not(windows))]
    {
        "file-0600"
    }
}

#[derive(Default, Serialize, Deserialize)]
struct SecretsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    keys: BTreeMap<String, String>,
    #[serde(default)]
    masks: BTreeMap<String, String>,
}

/// 受控 API Key 存储实例。刻意不实现包含明文的 `Debug`。
pub struct SecretsStore {
    path: PathBuf,
    keys: BTreeMap<String, String>,
    masks: BTreeMap<String, String>,
}

impl std::fmt::Debug for SecretsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsStore")
            .field("path", &self.path)
            .field("count", &self.keys.len())
            .field("storage", &storage_backend_name())
            .finish()
    }
}

/// 默认密钥文件路径（位于 `<data_dir>/secrets.json`）。
pub fn default_secrets_path() -> PathBuf {
    crate::data_dir::resolve(
        crate::data_dir::parse_cli_data_dir(&std::env::args().collect::<Vec<_>>()).as_deref(),
    )
    .path
    .join(DEFAULT_SECRETS_NAME)
}

impl SecretsStore {
    /// 创建一个指向指定路径的空存储（尚未落盘）。
    pub fn empty(path: PathBuf) -> Self {
        Self {
            path,
            keys: BTreeMap::new(),
            masks: BTreeMap::new(),
        }
    }

    /// 从默认路径加载；文件不存在时返回空存储。
    pub fn load_default() -> Self {
        let path = default_secrets_path();
        match Self::load(&path) {
            Ok(store) => store,
            Err(err) => {
                log::warn!("加载受控密钥库失败：{err}；将以空密钥库启动");
                Self::empty(path)
            }
        }
    }

    /// 从指定路径加载；文件不存在时返回空存储。
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::empty(path.to_path_buf()));
        }
        let raw =
            std::fs::read(path).map_err(|e| format!("读取密钥库失败 {}: {e}", path.display()))?;
        let parsed: SecretsFile = serde_json::from_slice(&raw)
            .map_err(|e| format!("密钥库格式无效 {}: {e}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            keys: parsed.keys,
            masks: parsed.masks,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 设置或更新某入口的 API Key（加密/收敛存储并立即原子落盘）。
    pub fn set(&mut self, entry_key: &str, plaintext: &str) -> Result<ApiKeyStatus, String> {
        let entry_key = entry_key.trim();
        let plaintext = plaintext.trim();
        if entry_key.is_empty() {
            return Err("入口 key 不能为空".to_string());
        }
        if plaintext.is_empty() {
            return Err("API Key 不能为空".to_string());
        }
        let encoded = protect_secret(plaintext)?;
        let mask = mask_api_key(plaintext);
        self.keys.insert(entry_key.to_string(), encoded);
        self.masks.insert(entry_key.to_string(), mask.clone());
        self.save()?;
        Ok(ApiKeyStatus {
            configured: true,
            mask: Some(mask),
            storage: storage_backend_name(),
        })
    }

    /// 清除某入口的 API Key 并原子落盘。
    pub fn clear(&mut self, entry_key: &str) -> Result<ApiKeyStatus, String> {
        let entry_key = entry_key.trim();
        self.keys.remove(entry_key);
        self.masks.remove(entry_key);
        self.save()?;
        Ok(ApiKeyStatus {
            configured: false,
            mask: None,
            storage: storage_backend_name(),
        })
    }

    /// 查询某入口的脱敏状态（不含明文）。
    pub fn status(&self, entry_key: &str) -> ApiKeyStatus {
        let configured = self.keys.contains_key(entry_key);
        ApiKeyStatus {
            configured,
            mask: if configured {
                self.masks
                    .get(entry_key)
                    .cloned()
                    .or_else(|| Some("***".to_string()))
            } else {
                None
            },
            storage: storage_backend_name(),
        }
    }

    /// 返回全部已配置入口的脱敏状态（不含明文）。
    pub fn statuses(&self) -> BTreeMap<String, ApiKeyStatus> {
        self.keys
            .keys()
            .map(|k| (k.clone(), self.status(k)))
            .collect()
    }

    /// 解密并读取单个入口的明文 Key（仅供转发与余额查询内部使用，严禁打印/返回给前端）。
    pub fn get_plaintext(&self, entry_key: &str) -> Result<Option<String>, String> {
        let Some(stored) = self.keys.get(entry_key) else {
            return Ok(None);
        };
        unprotect_secret(stored).map(Some)
    }

    /// 池化读取：计算 `(entryKey, keyId)` 在 `secrets.json` 中的存储键。
    /// `default` 直接复用旧 `entryKey` 键，实现旧单密钥零迁移映射。
    fn storage_key_for(entry_key: &str, key_id: &str) -> String {
        let e = entry_key.trim();
        let k = key_id.trim();
        if k.is_empty() || k == "default" {
            e.to_string()
        } else {
            format!("{e}::{k}")
        }
    }

    /// 设置 `(entryKey, keyId)` 对应的受控 API Key（DPAPI/权限收敛并原子落盘）。
    pub fn set_for_key(
        &mut self,
        entry_key: &str,
        key_id: &str,
        plaintext: &str,
    ) -> Result<ApiKeyStatus, String> {
        let e = entry_key.trim();
        if e.is_empty() {
            return Err("入口 key 不能为空".to_string());
        }
        let kid = if key_id.trim().is_empty() {
            "default"
        } else {
            key_id.trim()
        };
        if !crate::config::is_valid_key_id(kid) {
            return Err("Key id 不合法（仅支持字母、数字、-、_）".to_string());
        }
        if kid == "default" {
            return self.set(e, plaintext);
        }
        let p = plaintext.trim();
        if p.is_empty() {
            return Err("API Key 不能为空".to_string());
        }
        let encoded = protect_secret(p)?;
        let mask = mask_api_key(p);
        let sk = Self::storage_key_for(e, kid);
        self.keys.insert(sk.clone(), encoded);
        self.masks.insert(sk, mask.clone());
        self.save()?;
        Ok(ApiKeyStatus {
            configured: true,
            mask: Some(mask),
            storage: storage_backend_name(),
        })
    }

    /// 清除 `(entryKey, keyId)` 对应的 API Key 并落盘。
    pub fn clear_for_key(&mut self, entry_key: &str, key_id: &str) -> Result<ApiKeyStatus, String> {
        let e = entry_key.trim();
        if e.is_empty() {
            return Err("入口 key 不能为空".to_string());
        }
        let kid = if key_id.trim().is_empty() {
            "default"
        } else {
            key_id.trim()
        };
        if !crate::config::is_valid_key_id(kid) {
            return Err("Key id 不合法".to_string());
        }
        if kid == "default" {
            return self.clear(e);
        }
        let sk = Self::storage_key_for(e, kid);
        self.keys.remove(&sk);
        self.masks.remove(&sk);
        self.save()?;
        Ok(ApiKeyStatus {
            configured: false,
            mask: None,
            storage: storage_backend_name(),
        })
    }

    /// 解密读取 `(entryKey, keyId)` 的明文 Key（仅供转发与额度查询内部使用）。
    pub fn get_plaintext_for_key(
        &self,
        entry_key: &str,
        key_id: &str,
    ) -> Result<Option<String>, String> {
        let sk = Self::storage_key_for(entry_key, key_id);
        let Some(stored) = self.keys.get(&sk) else {
            return Ok(None);
        };
        unprotect_secret(stored).map(Some)
    }

    /// 查询 `(entryKey, keyId)` 的脱敏状态。
    pub fn status_for_key(&self, entry_key: &str, key_id: &str) -> ApiKeyStatus {
        self.status(&Self::storage_key_for(entry_key, key_id))
    }

    /// 返回某入口在密钥库中已有条目的 keyId 列表（`default` 排首位，其余按 keyId 排序）。
    pub fn configured_key_ids_for_entry(&self, entry_key: &str) -> Vec<String> {
        let prefix = format!("{}::", entry_key.trim());
        let mut out: Vec<String> = Vec::new();
        for k in self.keys.keys() {
            if k == entry_key.trim() {
                if !out.iter().any(|x| x == "default") {
                    out.insert(0, "default".to_string());
                }
            } else if let Some(suffix) = k.strip_prefix(&prefix) {
                if crate::config::is_valid_key_id(suffix) {
                    out.push(suffix.to_string());
                }
            }
        }
        out
    }

    /// 仅旧 `default` 槽位的明文映射（键为 `entryKey`，供旧单密钥代理路径使用）。
    pub fn resolved_default_map(&self) -> HashMap<String, String> {
        self.keys
            .keys()
            .filter(|k| !k.contains("::"))
            .filter_map(|k| {
                self.get_plaintext(k)
                    .ok()
                    .flatten()
                    .filter(|p| !p.is_empty())
                    .map(|p| (k.clone(), p))
            })
            .collect()
    }

    /// 解密全部池化 Key 为 `(entryKey, keyId)` → 明文映射（仅供启动注入代理内存）。
    pub fn resolved_pool_map(&self) -> HashMap<(String, String), String> {
        let mut out = HashMap::new();
        for sk in self.keys.keys() {
            let (entry, kid) = match sk.split_once("::") {
                Some((e, k)) => (e.to_string(), k.to_string()),
                None => (sk.clone(), "default".to_string()),
            };
            if let Ok(Some(plain)) = self.get_plaintext(sk) {
                if !plain.is_empty() {
                    out.insert((entry, kid), plain);
                }
            }
        }
        out
    }

    /// 解密所有可恢复的入口 Key，供代理运行时注入内存表。
    /// 单个条目损坏时记录不含凭据的告警并跳过（该入口在转发时将 fail closed）。
    pub fn resolved_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (entry_key, stored) in &self.keys {
            match unprotect_secret(stored) {
                Ok(plain) if !plain.is_empty() => {
                    out.insert(entry_key.clone(), plain);
                }
                Ok(_) => {}
                Err(err) => {
                    log::warn!(
                        "入口 {entry_key} 的受控密钥解密失败，已忽略（转发将 fail closed）：{err}"
                    );
                }
            }
        }
        out
    }

    fn save(&self) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| format!("密钥库路径无效：{}", self.path.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建密钥库目录失败 {}: {e}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("设置密钥库目录权限失败：{e}"))?;
            ensure_mode(parent, 0o700, "密钥库目录")?;
        }

        let payload = SecretsFile {
            version: 1,
            keys: self.keys.clone(),
            masks: self.masks.clone(),
        };
        let raw =
            serde_json::to_vec_pretty(&payload).map_err(|e| format!("序列化密钥库失败：{e}"))?;

        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            DEFAULT_SECRETS_NAME,
            uuid::Uuid::new_v4()
        ));
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp)
                .map_err(|e| format!("创建临时密钥文件失败 {}: {e}", tmp.display()))?;
            file.write_all(&raw)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("写入临时密钥文件失败 {}: {e}", tmp.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("设置密钥文件权限失败 {}: {e}", tmp.display()))?;
            ensure_mode(&tmp, 0o600, "密钥文件")?;
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("替换密钥库失败 {}: {e}", self.path.display()));
        }
        Ok(())
    }
}

/// Unix 上设置权限后复核实际权限位：未收敛到目标 mode 时 fail closed。
#[cfg(unix)]
fn ensure_mode(path: &Path, expected: u32, label: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("读取{label}权限失败：{e}"))?
        .permissions()
        .mode()
        & 0o777;
    if mode != expected {
        return Err(format!(
            "{label}权限未收敛（期望 {expected:o}，实际 {mode:o}）"
        ));
    }
    Ok(())
}

/// 按当前平台保护明文密钥。
pub fn protect_secret(plaintext: &str) -> Result<String, String> {
    #[cfg(windows)]
    {
        let cipher = dpapi_protect(plaintext.as_bytes(), DPAPI_ENTROPY)?;
        Ok(format!("{DPAPI_PREFIX}{}", hex::encode(cipher)))
    }
    #[cfg(not(windows))]
    {
        Ok(format!("{LOCAL_FILE_PREFIX}{plaintext}"))
    }
}

/// 解密/还原受保护的密钥；未知前缀或损坏密文一律 fail closed 返回 Err。
pub fn unprotect_secret(stored: &str) -> Result<String, String> {
    if let Some(hex_str) = stored.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            let cipher =
                hex::decode(hex_str).map_err(|_| "DPAPI 密文十六进制格式无效".to_string())?;
            let plain = dpapi_unprotect(&cipher, DPAPI_ENTROPY)?;
            String::from_utf8(plain).map_err(|_| "DPAPI 解密结果不是有效 UTF-8".to_string())
        }
        #[cfg(not(windows))]
        {
            let _ = hex_str;
            Err("当前平台不支持解密 Windows DPAPI 密钥".to_string())
        }
    } else if let Some(raw) = stored.strip_prefix(LOCAL_FILE_PREFIX) {
        Ok(raw.to_string())
    } else {
        Err("未知的密钥存储格式".to_string())
    }
}

#[cfg(windows)]
fn dpapi_protect(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};

    if data.is_empty() {
        return Err("待加密内容为空".to_string());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            windows::core::PCWSTR::null(),
            Some(&entropy_blob),
            None,
            None,
            0,
            &mut out_blob,
        )
    };
    if let Err(err) = ok {
        return Err(format!("DPAPI 加密失败：{err}"));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let result = slice.to_vec();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut core::ffi::c_void)));
    }
    Ok(result)
}

#[cfg(windows)]
fn dpapi_unprotect(cipher: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};

    if cipher.is_empty() {
        return Err("密文为空".to_string());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            0,
            &mut out_blob,
        )
    };
    if let Err(err) = ok {
        return Err(format!("DPAPI 解密失败：{err}"));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let result = slice.to_vec();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut core::ffi::c_void)));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_hides_middle_and_short_keys() {
        assert_eq!(mask_api_key("sk-1234567890abcdef"), "sk-...cdef");
        assert_eq!(mask_api_key("ab12345678wxyz"), "ab...wxyz");
        assert_eq!(mask_api_key("short"), "***");
        assert_eq!(mask_api_key("12345678"), "***");
    }

    #[test]
    fn debug_impl_does_not_leak_secrets() {
        let dir = crate::test_util::TempWorkDir::new("secrets-debug");
        let path = dir.join(DEFAULT_SECRETS_NAME);
        let mut store = SecretsStore::empty(path);
        let secret = "sk-synthetic-secret-value-9999";
        store.set("kimi1", secret).unwrap();
        let dbg = format!("{store:?}");
        assert!(!dbg.contains(secret));
        assert!(!dbg.contains("9999"));
    }

    #[test]
    fn roundtrip_save_load_and_clear() {
        let dir = crate::test_util::TempWorkDir::new("secrets-roundtrip");
        let path = dir.join(DEFAULT_SECRETS_NAME);
        let secret = "sk-synthetic-kimi-key-a1b2";

        let mut store = SecretsStore::load(&path).unwrap();
        let st = store.set("kimi1", secret).unwrap();
        assert!(st.configured);
        assert_eq!(st.mask.as_deref(), Some("sk-...a1b2"));

        #[cfg(windows)]
        {
            let disk = std::fs::read_to_string(&path).unwrap();
            assert!(!disk.contains(secret), "Windows 落盘文件不得含明文");
            assert!(disk.contains(DPAPI_PREFIX));
        }

        let reloaded = SecretsStore::load(&path).unwrap();
        assert_eq!(
            reloaded.get_plaintext("kimi1").unwrap().as_deref(),
            Some(secret)
        );
        assert_eq!(reloaded.status("kimi1").mask.as_deref(), Some("sk-...a1b2"));
        assert!(!reloaded.status("missing").configured);
        assert_eq!(
            reloaded.resolved_map().get("kimi1").map(String::as_str),
            Some(secret)
        );

        let mut reloaded = reloaded;
        let cleared = reloaded.clear("kimi1").unwrap();
        assert!(!cleared.configured);
        assert!(cleared.mask.is_none());
        assert_eq!(reloaded.get_plaintext("kimi1").unwrap(), None);
    }

    #[test]
    fn unprotect_rejects_unknown_format_and_bad_hex() {
        assert!(unprotect_secret("raw-plaintext").is_err());
        assert!(unprotect_secret("dpapi:not-hex").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_rejects_wrong_entropy_or_tampered_ciphertext() {
        let plain = b"sk-synthetic-entropy-test-1234";
        let cipher = dpapi_protect(plain, DPAPI_ENTROPY).unwrap();
        assert!(dpapi_unprotect(&cipher, b"wrong-entropy").is_err());
        let mut tampered = cipher.clone();
        tampered[0] ^= 0xFF;
        assert!(dpapi_unprotect(&tampered, DPAPI_ENTROPY).is_err());
    }

    #[cfg(unix)]
    fn assert_unix_permissions_converged(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "Unix 密钥文件权限必须为 0600");
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "Unix 密钥库父目录权限必须为 0700");
    }

    #[cfg(unix)]
    #[test]
    fn unix_ensure_mode_verifies_actual_permission_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_util::TempWorkDir::new("secrets-ensure-mode");
        std::fs::create_dir_all(&*dir).unwrap();
        let path = dir.join("perm-check.json");
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            ensure_mode(&path, 0o600, "测试文件").is_err(),
            "0644 文件不得通过 0600 权限收敛校验"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(ensure_mode(&path, 0o600, "测试文件").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn unix_secrets_file_uses_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_util::TempWorkDir::new("secrets-unix");
        let path = dir.join(DEFAULT_SECRETS_NAME);
        let mut store = SecretsStore::empty(path.clone());
        store.set("entry1", "sk-synthetic-unix-abcd").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn pool_keys_default_compat_roundtrip_masks_and_no_plaintext() {
        let dir = crate::test_util::TempWorkDir::new("secrets-pool");
        let path = dir.join(DEFAULT_SECRETS_NAME);
        let s_default = "sk-synthetic-default-1111";
        let s_two = "sk-synthetic-second-2222";

        let mut store = SecretsStore::empty(path.clone());
        // 旧 set 等价于 default 槽位。
        store.set("kimi", s_default).unwrap();
        assert_eq!(
            store
                .get_plaintext_for_key("kimi", "default")
                .unwrap()
                .as_deref(),
            Some(s_default)
        );
        store.set_for_key("kimi", "key2", s_two).unwrap();
        assert_eq!(
            store
                .get_plaintext_for_key("kimi", "key2")
                .unwrap()
                .as_deref(),
            Some(s_two)
        );
        assert_eq!(
            store
                .get_plaintext_for_key("kimi", "default")
                .unwrap()
                .as_deref(),
            Some(s_default)
        );
        let st2 = store.status_for_key("kimi", "key2");
        assert!(st2.configured);
        assert_eq!(st2.mask.as_deref(), Some("sk-...2222"));

        // 磁盘存储键 default 仍叫 "kimi"，非 default 为 "kimi::key2"；格式与权限按平台安全模型分别断言。
        let disk = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert!(v["keys"].get("kimi").is_some());
        assert!(v["keys"].get("kimi::key2").is_some());
        assert!(v["keys"].get("kimi::default").is_none());
        // 掩码映射在所有平台都不含完整明文。
        assert!(!v["masks"].to_string().contains(s_default));
        assert!(!v["masks"].to_string().contains(s_two));

        #[cfg(windows)]
        {
            assert!(
                !disk.contains(s_default) && !disk.contains(s_two),
                "Windows 落盘文件不得含明文"
            );
            for key_name in ["kimi", "kimi::key2"] {
                let stored = v["keys"][key_name].as_str().expect("密钥条目为字符串");
                let hex_part = stored
                    .strip_prefix(DPAPI_PREFIX)
                    .expect("Windows 条目必须为 dpapi: 格式");
                assert!(!hex_part.is_empty() && hex::decode(hex_part).is_ok());
            }
        }
        #[cfg(unix)]
        {
            assert_eq!(storage_backend_name(), "file-0600");
            for key_name in ["kimi", "kimi::key2"] {
                let stored = v["keys"][key_name].as_str().expect("密钥条目为字符串");
                assert!(
                    stored.starts_with(LOCAL_FILE_PREFIX),
                    "Unix 条目须为 local-file: 受控文件格式"
                );
            }
            assert_unix_permissions_converged(&path);
        }

        // 重新加载后加解密与池映射正确；Debug 与状态序列化不含明文。
        let reloaded = SecretsStore::load(&path).unwrap();
        let pool_map = reloaded.resolved_pool_map();
        assert_eq!(
            pool_map
                .get(&("kimi".to_string(), "default".to_string()))
                .map(String::as_str),
            Some(s_default)
        );
        assert_eq!(
            pool_map
                .get(&("kimi".to_string(), "key2".to_string()))
                .map(String::as_str),
            Some(s_two)
        );
        let defaults_only = reloaded.resolved_default_map();
        assert_eq!(
            defaults_only.get("kimi").map(String::as_str),
            Some(s_default)
        );
        assert_eq!(defaults_only.len(), 1);
        let dbg = format!("{reloaded:?}");
        assert!(
            !dbg.contains(s_default) && !dbg.contains(s_two),
            "Debug 不得含明文"
        );
        for (kid, mask) in [("default", "sk-...1111"), ("key2", "sk-...2222")] {
            let st = reloaded.status_for_key("kimi", kid);
            assert_eq!(st.mask.as_deref(), Some(mask));
            let st_json = serde_json::to_string(&st).unwrap();
            assert!(!st_json.contains(s_default) && !st_json.contains(s_two));
            let st_val: serde_json::Value = serde_json::from_str(&st_json).unwrap();
            assert_eq!(
                st_val.as_object().map(|o| o.len()),
                Some(3),
                "状态序列化仅含 configured/mask/storage 三字段"
            );
        }

        let mut reloaded = reloaded;
        reloaded.clear_for_key("kimi", "key2").unwrap();
        assert_eq!(
            reloaded.get_plaintext_for_key("kimi", "key2").unwrap(),
            None
        );
        assert_eq!(
            reloaded
                .get_plaintext_for_key("kimi", "default")
                .unwrap()
                .as_deref(),
            Some(s_default)
        );
        // 删除一槽重写后复验：被删槽明文从落盘文件消失；Unix 权限仍 0700/0600；重载往返一致。
        let disk_after_clear = std::fs::read_to_string(&path).unwrap();
        assert!(
            !disk_after_clear.contains(s_two),
            "已清除槽位的明文不得残留在密钥库文件中"
        );
        #[cfg(windows)]
        assert!(!disk_after_clear.contains(s_default));
        #[cfg(unix)]
        assert_unix_permissions_converged(&path);
        let reloaded_after_clear = SecretsStore::load(&path).unwrap();
        assert_eq!(
            reloaded_after_clear
                .get_plaintext_for_key("kimi", "default")
                .unwrap()
                .as_deref(),
            Some(s_default)
        );
        assert_eq!(
            reloaded_after_clear
                .get_plaintext_for_key("kimi", "key2")
                .unwrap(),
            None
        );
        assert!(reloaded.set_for_key("kimi", "bad/id", "x").is_err());
        assert_eq!(
            reloaded.configured_key_ids_for_entry("kimi"),
            vec!["default".to_string()]
        );
    }
}
