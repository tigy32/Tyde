use std::io::Write;
use std::path::{Path, PathBuf};

use devtools_protocol::CONFIGURED_HOST_STORE_PATH_ENV;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

pub use host_config::{
    ConfiguredHost, ConfiguredHostStore, HostTransportConfig, LOCAL_HOST_ID,
    RemoteHostLifecycleConfig, UpsertConfiguredHostRequest,
};

#[derive(Debug, Clone)]
pub struct HostStore {
    commands: mpsc::UnboundedSender<StoreCommand>,
}

type Reply<T> = oneshot::Sender<Result<T, String>>;

#[derive(Debug)]
enum StoreCommand {
    List(Reply<ConfiguredHostStore>),
    Get(String, Reply<Option<ConfiguredHost>>),
    Upsert(UpsertConfiguredHostRequest, Reply<ConfiguredHostStore>),
    Remove(String, Reply<ConfiguredHostStore>),
    Select(Option<String>, Reply<ConfiguredHostStore>),
    Device(Reply<protocol::ClientDevice>),
}

struct DiskStore {
    path: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoreFile {
    hosts: Vec<ConfiguredHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_host_id: Option<String>,
}

impl HostStore {
    pub async fn load(path: PathBuf) -> Result<Self, String> {
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let (ready, initialized) = oneshot::channel();
        // One blocking owner keeps each read/modify/sync/rename indivisible,
        // including when an invoke's caller stops waiting for its reply.
        std::thread::Builder::new()
            .name("configured-host-store".to_owned())
            .spawn(move || {
                let result = DiskStore::read_from_disk(&path).map(|_| ());
                let failed = result.is_err();
                if ready.send(result).is_err() || failed {
                    return;
                }
                let store = DiskStore { path };
                while let Some(command) = receiver.blocking_recv() {
                    match command {
                        StoreCommand::List(reply) => {
                            let _ = reply.send(store.list());
                        }
                        StoreCommand::Get(id, reply) => {
                            let _ = reply.send(store.get(&id));
                        }
                        StoreCommand::Upsert(request, reply) => {
                            let _ = reply.send(store.upsert(request));
                        }
                        StoreCommand::Remove(id, reply) => {
                            let _ = reply.send(store.remove(&id));
                        }
                        StoreCommand::Select(id, reply) => {
                            let _ = reply.send(store.set_selected_host(id));
                        }
                        StoreCommand::Device(reply) => {
                            let _ = reply.send(store.device());
                        }
                    }
                }
            })
            .map_err(|error| format!("Failed to start host store worker: {error}"))?;
        initialized
            .await
            .map_err(|_| "Host store worker stopped during initialization".to_owned())??;
        Ok(Self { commands })
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> StoreCommand,
    ) -> Result<T, String> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(command(reply))
            .map_err(|_| "Host store worker stopped".to_owned())?;
        response
            .await
            .map_err(|_| "Host store worker stopped before replying".to_owned())?
    }

    pub async fn list(&self) -> Result<ConfiguredHostStore, String> {
        self.request(StoreCommand::List).await
    }

    pub async fn get(&self, host_id: &str) -> Result<Option<ConfiguredHost>, String> {
        self.request(|reply| StoreCommand::Get(host_id.to_owned(), reply))
            .await
    }

    pub async fn upsert(
        &self,
        request: UpsertConfiguredHostRequest,
    ) -> Result<ConfiguredHostStore, String> {
        self.request(|reply| StoreCommand::Upsert(request, reply))
            .await
    }

    pub async fn remove(&self, host_id: &str) -> Result<ConfiguredHostStore, String> {
        self.request(|reply| StoreCommand::Remove(host_id.to_owned(), reply))
            .await
    }

    pub async fn set_selected_host(
        &self,
        host_id: Option<String>,
    ) -> Result<ConfiguredHostStore, String> {
        self.request(|reply| StoreCommand::Select(host_id, reply))
            .await
    }

    /// This installation's permanent identity, created on first use.
    pub async fn device(&self) -> Result<protocol::ClientDevice, String> {
        self.request(StoreCommand::Device).await
    }

    pub fn default_path() -> Result<PathBuf, String> {
        if let Ok(path) = std::env::var(CONFIGURED_HOST_STORE_PATH_ENV) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed));
            }
        }

        Ok(server::paths::home_dir()?
            .join(".tyde")
            .join("configured_hosts.json"))
    }
}

impl DiskStore {
    fn list(&self) -> Result<ConfiguredHostStore, String> {
        Self::read_from_disk(&self.path)
    }

    pub fn get(&self, host_id: &str) -> Result<Option<ConfiguredHost>, String> {
        let store = Self::read_from_disk(&self.path)?;
        Ok(store.hosts.into_iter().find(|host| host.id == host_id))
    }

    pub fn upsert(
        &self,
        request: UpsertConfiguredHostRequest,
    ) -> Result<ConfiguredHostStore, String> {
        self.read_modify_write(|store| {
            let label = validate_label(&request.label)?;
            validate_transport(&request.transport)?;

            let id = request
                .id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string());

            if id == LOCAL_HOST_ID
                && !matches!(request.transport, HostTransportConfig::LocalEmbedded)
            {
                return Err("local host transport must remain local_embedded".to_string());
            }

            let host = ConfiguredHost {
                id: id.clone(),
                label,
                transport: request.transport,
                auto_connect: request.auto_connect,
            };

            if let Some(existing) = store.hosts.iter_mut().find(|existing| existing.id == id) {
                *existing = host;
            } else {
                store.hosts.push(host);
            }

            normalize_store(store);
            Ok(())
        })
    }

    pub fn remove(&self, host_id: &str) -> Result<ConfiguredHostStore, String> {
        if host_id == LOCAL_HOST_ID {
            return Err("cannot remove local host".to_string());
        }

        self.read_modify_write(|store| {
            let original_len = store.hosts.len();
            store.hosts.retain(|host| host.id != host_id);
            if store.hosts.len() == original_len {
                return Err(format!("configured host '{}' not found", host_id));
            }
            normalize_store(store);
            Ok(())
        })
    }

    pub fn set_selected_host(
        &self,
        host_id: Option<String>,
    ) -> Result<ConfiguredHostStore, String> {
        self.read_modify_write(|store| {
            if let Some(ref host_id) = host_id
                && !store.hosts.iter().any(|host| &host.id == host_id)
            {
                return Err(format!("configured host '{}' not found", host_id));
            }
            store.selected_host_id = host_id;
            normalize_store(store);
            Ok(())
        })
    }

    fn device(&self) -> Result<protocol::ClientDevice, String> {
        let path = self.path.with_file_name("client_device_id");
        let id = match std::fs::read_to_string(&path) {
            Ok(id) => Uuid::parse_str(id.trim())
                .map_err(|error| format!("Failed to read {}: {error}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let id = Uuid::new_v4();
                write_atomically(&path, id.to_string().as_bytes())?;
                id
            }
            Err(error) => return Err(format!("Failed to read {}: {error}", path.display())),
        };
        let name = gethostname::gethostname().to_string_lossy().into_owned();
        Ok(protocol::ClientDevice {
            id: protocol::ClientDeviceId(id.to_string()),
            name: name.strip_suffix(".local").unwrap_or(&name).to_owned(),
        })
    }

    fn read_modify_write<F>(&self, modify: F) -> Result<ConfiguredHostStore, String>
    where
        F: FnOnce(&mut ConfiguredHostStore) -> Result<(), String>,
    {
        let mut store = Self::read_from_disk(&self.path)?;
        modify(&mut store)?;
        Self::save(&self.path, &store)?;
        Ok(store)
    }

    fn read_from_disk(path: &Path) -> Result<ConfiguredHostStore, String> {
        tracing::debug!(target: crate::logging::HOST_IO_TRACE_TARGET, "host.config event=disk_read");
        let store = match std::fs::read_to_string(path) {
            Ok(contents) => {
                let file = serde_json::from_str::<StoreFile>(&contents).map_err(|err| {
                    format!("Failed to parse host store {}: {err}", path.display())
                })?;
                ConfiguredHostStore {
                    hosts: file.hosts,
                    selected_host_id: file.selected_host_id,
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ConfiguredHostStore {
                hosts: Vec::new(),
                selected_host_id: None,
            },
            Err(err) => {
                return Err(format!(
                    "Failed to read host store {}: {err}",
                    path.display()
                ));
            }
        };

        let mut normalized = store;
        normalize_store(&mut normalized);
        Ok(normalized)
    }

    fn save(path: &Path, store: &ConfiguredHostStore) -> Result<(), String> {
        tracing::debug!(target: crate::logging::HOST_IO_TRACE_TARGET, "host.config event=disk_write");
        let json = serde_json::to_string_pretty(&StoreFile {
            hosts: store.hosts.clone(),
            selected_host_id: store.selected_host_id.clone(),
        })
        .map_err(|err| format!("Failed to serialize host store: {err}"))?;

        write_atomically(path, json.as_bytes())
    }
}

fn write_atomically(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Host store path has no parent: {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Host store path has no file name: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("Failed to create host store directory: {err}"))?;

    let tmp_path = parent.join(format!(".{name}.tmp"));
    let mut file = std::fs::File::create(&tmp_path)
        .map_err(|err| format!("Failed to create temp host store file: {err}"))?;
    file.write_all(contents)
        .map_err(|err| format!("Failed to write temp host store file: {err}"))?;
    file.sync_all()
        .map_err(|err| format!("Failed to sync temp host store file: {err}"))?;
    std::fs::rename(&tmp_path, path).map_err(|err| {
        format!(
            "Failed to atomically replace host store {}: {err}",
            path.display()
        )
    })
}

fn normalize_store(store: &mut ConfiguredHostStore) {
    let mut local_seen = false;
    store.hosts.retain(|host| {
        if host.id == LOCAL_HOST_ID {
            if local_seen {
                return false;
            }
            local_seen = true;
        }
        true
    });

    if let Some(local) = store.hosts.iter_mut().find(|host| host.id == LOCAL_HOST_ID) {
        local.transport = HostTransportConfig::LocalEmbedded;
        if local.label.trim().is_empty() {
            local.label = "Local".to_string();
        }
    } else {
        store.hosts.push(default_local_host());
    }

    store
        .hosts
        .sort_by(|left, right| match (left.id.as_str(), right.id.as_str()) {
            (LOCAL_HOST_ID, LOCAL_HOST_ID) => std::cmp::Ordering::Equal,
            (LOCAL_HOST_ID, _) => std::cmp::Ordering::Less,
            (_, LOCAL_HOST_ID) => std::cmp::Ordering::Greater,
            _ => left.label.to_lowercase().cmp(&right.label.to_lowercase()),
        });

    if store
        .selected_host_id
        .as_ref()
        .is_none_or(|selected| !store.hosts.iter().any(|host| &host.id == selected))
    {
        store.selected_host_id = Some(LOCAL_HOST_ID.to_string());
    }
}

fn default_local_host() -> ConfiguredHost {
    ConfiguredHost {
        id: LOCAL_HOST_ID.to_string(),
        label: "Local".to_string(),
        transport: HostTransportConfig::LocalEmbedded,
        auto_connect: true,
    }
}

fn validate_label(label: &str) -> Result<String, String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err("host label must not be empty".to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_transport(transport: &HostTransportConfig) -> Result<(), String> {
    match transport {
        HostTransportConfig::LocalEmbedded => Ok(()),
        HostTransportConfig::SshStdio {
            ssh_destination, ..
        } => {
            if ssh_destination.trim().is_empty() {
                return Err("ssh_destination must not be empty".to_string());
            }
            if ssh_destination.trim_start().starts_with('-') {
                return Err("ssh_destination must not start with '-'".to_string());
            }
            Ok(())
        }
    }
}
