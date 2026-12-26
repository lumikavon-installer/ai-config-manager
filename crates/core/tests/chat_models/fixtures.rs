use super::*;
use std::{path::PathBuf, sync::Arc};

struct TestVault(u8);

impl Vault for TestVault {
    fn get_key(&self) -> Result<Option<SecretKey>> {
        Ok(Some(SecretKey::new([self.0; 32])))
    }

    fn create_key(&self) -> Result<SecretKey> {
        Ok(SecretKey::new([self.0; 32]))
    }
}

pub(super) fn test_store(
    directory: &tempfile::TempDir,
    name: &str,
    vault_byte: u8,
) -> (Store, PathBuf) {
    let path = directory.path().canonicalize().unwrap().join(name);
    (
        Store::new(path.clone(), Arc::new(TestVault(vault_byte))),
        path,
    )
}

pub(super) fn request(
    id: &str,
    revision: &str,
    key: Option<&str>,
    encrypt: bool,
) -> SaveChatModelRequest {
    SaveChatModelRequest {
        id: id.into(),
        base_url: "https://gateway.example/v1".into(),
        model: format!("model-{id}"),
        pricing: ChatModelPricing::Free,
        size: ChatModelSize::Small,
        api_key: key.map(str::to_owned),
        revision: revision.into(),
        encrypt,
    }
}
