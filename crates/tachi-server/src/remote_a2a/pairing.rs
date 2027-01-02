//! Offline pin exchange. The operator authenticates the invitation out of band.
//! The digest detects corruption. Actual key possession is proven by mTLS.
use super::config::{public_key_digest, read_operator_file, GatewayConfig};
use super::profile::parse_unique_bounded;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{error::Error, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const SCHEMA: &str = "tachi.remote_pair_invite.v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Invite {
    schema_version: String,
    agent_identity_id: String,
    host_id: String,
    trust_domain: String,
    endpoint: String,
    public_key_sha256: String,
    ca_sha256: String,
    issued_at: String,
    expires_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    invite_digest: String,
}

fn ca_digest(config: &GatewayConfig) -> Result<String> {
    let bytes = read_operator_file(&config.peer_ca, false)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

impl Invite {
    fn refresh_digest(&mut self) -> Result<()> {
        self.invite_digest.clear();
        self.invite_digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&self)?));
        Ok(())
    }

    fn verify(&mut self, config: &GatewayConfig, now: Timestamp) -> Result<()> {
        let supplied = std::mem::take(&mut self.invite_digest);
        self.refresh_digest()?;
        let issued = self.issued_at.parse::<Timestamp>()?;
        let expires = self.expires_at.parse::<Timestamp>()?;
        if self.schema_version != SCHEMA
            || supplied != self.invite_digest
            || issued > now
            || expires <= now
            || self.trust_domain != config.trust_domain
            || self.ca_sha256 != ca_digest(config)?
        {
            return Err("invalid, expired or mismatched remote pairing invitation".into());
        }
        Ok(())
    }
}

pub(super) fn export(path: &Path, ttl: u32, output: Option<&Path>) -> Result<()> {
    if ttl == 0 {
        return Err("pairing lifetime must be positive".into());
    }
    let (config, _) = GatewayConfig::load_source(path, true)?;
    let now = Timestamp::now();
    let mut invite = Invite {
        schema_version: SCHEMA.into(),
        public_key_sha256: public_key_digest(&config.certificates()?[0])?,
        ca_sha256: ca_digest(&config)?,
        agent_identity_id: config.agent_identity_id,
        host_id: config.host_id,
        trust_domain: config.trust_domain,
        endpoint: config
            .public_endpoint
            .ok_or("pair-export requires public_endpoint")?,
        issued_at: now.to_string(),
        expires_at: (now + jiff::SignedDuration::from_secs(i64::from(ttl))).to_string(),
        invite_digest: String::new(),
    };
    invite.refresh_digest()?;
    let text = serde_json::to_string_pretty(&invite)?;
    if let Some(output) = output {
        write_private(output, text.as_bytes(), false)?;
    } else {
        println!("{text}");
    }
    Ok(())
}

pub(super) fn enroll(path: &Path, input: &Path) -> Result<()> {
    let (config, original) = GatewayConfig::load_source(path, true)?;
    let value = parse_unique_bounded(&read_operator_file(input, true)?, 64 * 1024)
        .map_err(|_| "invalid remote pairing invitation JSON")?;
    if !value.is_object() {
        return Err("expected a remote pairing invitation object".into());
    }
    let mut invite: Invite = serde_json::from_value(value)?;
    invite.verify(&config, Timestamp::now())?;
    let summary = json!({"agent_identity_id":invite.agent_identity_id,"host_id":invite.host_id,
        "public_key_sha256":invite.public_key_sha256,"endpoint":invite.endpoint});
    let mut document =
        parse_unique_bounded(&original, 64 * 1024).map_err(|_| "invalid gateway JSON")?;
    let peers = document["peers"].as_array_mut().ok_or("missing peers")?;
    if let Some(peer) = peers
        .iter_mut()
        .find(|peer| peer["agent_identity_id"] == invite.agent_identity_id)
    {
        for (key, value) in summary.as_object().expect("peer object") {
            peer[key] = value.clone();
        }
    } else {
        peers.push(summary.clone());
    }
    let bytes = serde_json::to_vec_pretty(&document)?;
    GatewayConfig::validate_source(&config.canonical_config_path, &bytes, false)?;
    if read_operator_file(path, true)? != original {
        return Err("gateway configuration changed during pairing".into());
    }
    write_private(&config.canonical_config_path, &bytes, true)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    use memcore::anchored_fs::{AnchoredDirectory, CreateFileOutcome};
    if !path.is_absolute() {
        return Err("pairing paths must be absolute".into());
    }
    if replace {
        crate::utils::write_owner_only_file_atomic(path, bytes)?;
    } else {
        let dir = AnchoredDirectory::open_absolute(
            &path
                .parent()
                .ok_or("missing output directory")?
                .canonicalize()?,
        )?;
        if dir.create_file_exclusive(path.file_name().ok_or("missing output name")?, bytes)?
            != CreateFileOutcome::Created
        {
            return Err("invitation output already exists".into());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_private(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    use crate::managed_run_control::windows_status::{
        delete_by_handle, open_relative, rename_child, DirectoryAuthority, PrivateSecurity, UserSid,
    };
    use std::io::Write;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_WRITE_THROUGH,
    };
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{DELETE, FILE_SHARE_READ, READ_CONTROL},
    };
    let dir = DirectoryAuthority::open(path.parent().ok_or("missing pairing directory")?, 0)
        .map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid pairing filename")?;
    let security = PrivateSecurity::for_user(&UserSid::process()?)?;
    let mut file = open_relative(
        dir.directory(),
        format!(".pair-{}", uuid::Uuid::new_v4()).as_ref(),
        GENERIC_WRITE | READ_CONTROL | DELETE,
        FILE_SHARE_READ,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_WRITE_THROUGH,
        Some(&security),
    )?;
    let result: Result<()> = (|| {
        super::windows::regular(&file)?;
        super::windows::check_acl(&file, true, true)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        rename_child(&file, dir.directory(), name, replace)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = delete_by_handle(&file);
    }
    result?;
    file.sync_all()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    // Public fixture only. Parsing extracts the SPKI without a network handshake.
    const CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBWDCB/qADAgECAhQhB4+QoXdkFP1jVJTu6WuAN0MVWTAKBggqhkjOPQQDAjAS
MRAwDgYDVQQDDAdmaXh0dXJlMB4XDTI2MTIzMTA4NTc0NloXDTI3MDEwMTA4NTc0
NlowEjEQMA4GA1UEAwwHZml4dHVyZTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IA
BBI+nO9PxvYslg07sUgMOEaeD3e02k0BkdGzQMf3O4a/KXRjPqJIO2Jz+zjefmFs
+mwg16kk5A462/kXsUX36zCjMjAwMB0GA1UdDgQWBBQ/PY7k64Ggq72Uf3du1oxx
cWblCTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0kAMEYCIQCUOYbswQ2O
XxqZrgD/5/0PC3//jL6e/FZUW0VZOYFu/gIhAOuZOhPigTSifJpTMF+WvDtwQ3su
Uu8CgInymUsuOpmC
-----END CERTIFICATE-----
";

    #[test]
    fn private_pairing_round_trip_preserves_grants_and_rejects_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let cert = root.join("public.pem");
        write_private(&cert, CERT.as_bytes(), false).unwrap();
        let config = |id: &str| {
            let path = root.join(id);
            let document = json!({"schema_version":"tachi.remote_gateway.v1","agent_identity_id":id,"host_id":id,
                "issuer_id":"issuer","trust_domain":"owner","home":root,"bind":"127.0.0.1:1",
                "public_endpoint":"https://host.example","certificate":cert,"private_key":root.join("key"),
                "peer_ca":cert,"peers":[]});
            write_private(&path, document.to_string().as_bytes(), false).unwrap();
            path
        };
        let sender = config("sender");
        let receiver = config("receiver");
        let path = root.join("invite");
        export(&sender, 300, Some(&path)).unwrap();
        let original = fs::read(&path).unwrap();
        let mut invite: Invite = serde_json::from_slice(&original).unwrap();
        let duplicate = String::from_utf8(original.clone()).unwrap().replacen(
            '{',
            r#"{"host_id":"sender","#,
            1,
        );
        fs::write(&path, duplicate).unwrap();
        assert!(enroll(&receiver, &path).is_err());
        for field in ["trust_domain", "ca_sha256", "expires_at", "invite_digest"] {
            let mut invalid: Invite = serde_json::from_slice(&original).unwrap();
            match field {
                "trust_domain" => invalid.trust_domain = "wrong".into(),
                "ca_sha256" => invalid.ca_sha256 = "0".repeat(64),
                "expires_at" => invalid.expires_at = "2000-01-01T00:00:00Z".into(),
                _ => (),
            }
            invalid.refresh_digest().unwrap();
            if field == "invite_digest" {
                invalid.invite_digest = "0".repeat(64);
            }
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(enroll(&receiver, &path).is_err());
        }
        fs::write(&path, &original).unwrap();
        enroll(&receiver, &path).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&receiver).unwrap()).unwrap();
        value["peers"][0]["repositories"] =
            json!([{"repository":"a/b","jobs":["review_revision"]}]);
        fs::write(&receiver, value.to_string()).unwrap();
        invite.host_id = "updated".into();
        invite.refresh_digest().unwrap();
        fs::write(&path, serde_json::to_vec(&invite).unwrap()).unwrap();
        enroll(&receiver, &path).unwrap();
        let loaded = GatewayConfig::load(&receiver).unwrap();
        assert_eq!(loaded.peers.len(), 1);
        assert_eq!(loaded.peers[0].host_id, "updated");
        assert_eq!(loaded.peers[0].repositories.len(), 1);
        for file in [&path, &receiver] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(enroll(&receiver, &path).is_err());
    }
}
