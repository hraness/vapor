use super::sync_worker::Transport;
use axum::body::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vapor_store::{FIRST_PARTY_PUBLISHER, SignedPackage, VaporStore, hex_encode};
use vapord::registry::{Reply, Request, Selector, valid_digest};
const ORIGIN: &str = "https://registry.vapor.town";
#[derive(Serialize, Deserialize)]
struct Index {
    schema: u8,
    packages: Vec<Entry>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    version: String,
    publisher: String,
    sha256: String,
    bytes: usize,
}

fn parse_index(raw: &[u8]) -> Result<Index, (u16, String)> {
    let invalid = || (502, "Invalid public package index".into());
    if raw.len() > 512 * 1024 {
        return Err(invalid());
    }
    let index: Index = serde_json::from_slice(raw).map_err(|_| invalid())?;
    if index.schema != 1 || index.packages.len() > 1024 {
        return Err(invalid());
    }
    let mut versions = std::collections::BTreeSet::new();
    for e in &index.packages {
        if !e.id.starts_with("@vapor/")
            || e.id.len() > 128
            || !e.id[7..]
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || e.id.len() == 7
            || e.version.split('.').count() != 3
            || !e
                .version
                .split('.')
                .all(|v| v.parse::<u32>().is_ok_and(|n| n.to_string() == v))
            || e.publisher != FIRST_PARTY_PUBLISHER.trim()
            || !valid_digest(&e.sha256)
            || !(1..=512 * 1024).contains(&e.bytes)
            || !versions.insert((&e.id, &e.version))
        {
            return Err(invalid());
        }
    }
    Ok(index)
}
fn verify(entry: &Entry, sel: &Selector, bytes: &[u8]) -> Result<SignedPackage, (u16, String)> {
    let invalid = || (422, "Package integrity verification failed".into());
    if bytes.len() != entry.bytes
        || sel.sha256 != entry.sha256
        || hex_encode(&Sha256::digest(bytes)) != entry.sha256
    {
        return Err(invalid());
    }
    let bundle: SignedPackage = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if bundle.id != entry.id || bundle.version != entry.version {
        return Err(invalid());
    }
    vapor_store::verify_plugin_bundle_ed25519(
        &entry.publisher,
        &bundle.signature,
        &bundle.id,
        &bundle.version,
        bundle.source.as_bytes(),
        &bundle.permissions,
    )
    .map_err(|_| invalid())?;
    vapor_app_core::TsPluginEngine::new()
        .register_ts_plugin(&bundle.id, &bundle.source)
        .map_err(|_| invalid())?;
    Ok(bundle)
}
async fn exchange(client: &Transport, request: Request) -> Reply {
    let unavailable = |_: String| (503, "Public package registry unavailable".to_owned());
    let db = request
        .database
        .as_deref()
        .map(|path| VaporStore::open(path, &request.host))
        .transpose()
        .map_err(|_| (503, "Workspace storage unavailable".into()))?;
    if request.action == "list" {
        let mut packages = match &db {
            Some(db) => db
                .shareable_registry_index()
                .map_err(|_| (503, "Cannot read local registry".into()))?,
            None => vec![],
        };
        match client
            .call("GET", "/index.json", Bytes::new(), "application/json")
            .await
        {
            Ok(raw) => {
                for entry in parse_index(&raw)?.packages {
                    if !packages
                        .iter()
                        .any(|p| p["id"] == entry.id && p["sha256"] == entry.sha256)
                    {
                        packages.push(
                            serde_json::to_value(entry)
                                .map_err(|_| (500, "Cannot render entry".into()))?,
                        );
                    }
                }
            }
            Err(e) if packages.is_empty() => return Err(unavailable(e)),
            Err(_) => {}
        }
        return Ok(serde_json::json!({"schema":1,"packages":packages}));
    }
    let db = db.ok_or((503, "Durable workspace unavailable".into()))?;
    let sel = request
        .selector
        .ok_or((400, "Missing package selector".into()))?;
    if request.action == "blob" {
        let (raw, publisher) = db
            .shareable_registry_blob(&sel.sha256)
            .map_err(|_| (422, "Invalid stored package".into()))?
            .ok_or((404, "Package unavailable".into()))?;
        use base64::Engine;
        return Ok(
            serde_json::json!({"sha256":sel.sha256,"bytes":raw.len(),"publisher":publisher,"encoding":"base64","data":base64::engine::general_purpose::STANDARD.encode(raw)}),
        );
    }
    let local = db
        .shareable_registry_blob(&sel.sha256)
        .map_err(|_| (503, "Cannot read local package".into()))?;
    let (entry, bytes) = if let Some((raw, publisher)) = local {
        (
            Entry {
                id: sel.id.clone(),
                version: sel.version.clone(),
                sha256: sel.sha256.clone(),
                publisher,
                bytes: raw.len(),
            },
            Bytes::from(raw),
        )
    } else {
        if !sel.id.starts_with("@vapor/") {
            return Err((404, "Package unavailable".into()));
        }
        let raw = client
            .call("GET", "/index.json", Bytes::new(), "application/json")
            .await
            .map_err(unavailable)?;
        let entry = parse_index(&raw)?
            .packages
            .into_iter()
            .find(|e| e.id == sel.id && e.version == sel.version && e.sha256 == sel.sha256)
            .ok_or((404, "Pinned package unavailable".into()))?;
        let bytes = client
            .call(
                "GET",
                &format!("/blobs/{}.vpkg", entry.sha256),
                Bytes::new(),
                "application/octet-stream",
            )
            .await
            .map_err(unavailable)?;
        (entry, bytes)
    };
    verify(&entry, &sel, &bytes)?;
    let token = match request.action.as_str() {
        "preview" => None,
        "install" if sel.approve_permissions => Some(
            sel.approval_token
                .as_deref()
                .ok_or((400, "Approval required".into()))?,
        ),
        _ => return Err((400, "Approval required".into())),
    };
    let preview = db
        .registry_package(
            &bytes,
            &entry.publisher,
            &entry.sha256,
            &request.host,
            token,
            vapord::DaemonState::now_secs(),
        )
        .map_err(|s| {
            if s == "stale approval" || s.contains("installed publisher") {
                (409, s)
            } else {
                (422, s)
            }
        })?;
    serde_json::to_value(preview).map_err(|_| (500, "Cannot render preview".into()))
}
pub(super) fn execute(input: &[u8]) -> Result<(), String> {
    let request = serde_json::from_slice(input).map_err(|_| "Invalid registry request")?;
    let client = Transport::new(ORIGIN, "")?;
    let reply = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(exchange(&client, request));
    serde_json::to_writer(std::io::stdout().lock(), &reply).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn files() -> (Index, std::path::PathBuf) {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../registry");
        (
            parse_index(&std::fs::read(root.join("index.json")).unwrap()).unwrap(),
            root,
        )
    }
    #[test]
    fn real_signed_bundles_bind_revision_publisher_scopes_and_target() {
        let (index, root) = files();
        for entry in &index.packages {
            let bytes =
                std::fs::read(root.join("blobs").join(format!("{}.vpkg", entry.sha256))).unwrap();
            let mut selector = Selector {
                id: entry.id.clone(),
                version: entry.version.clone(),
                sha256: entry.sha256.clone(),
                ..Default::default()
            };
            verify(entry, &selector, &bytes).unwrap();
            let store = VaporStore::open_in_memory("review").unwrap();
            let preview = store
                .registry_package(&bytes, &entry.publisher, &entry.sha256, "one", None, 1)
                .unwrap();
            assert!(preview.added_permissions.requires_approval());
            assert!(store.list_registered_plugins().unwrap().is_empty());
            assert!(
                store
                    .registry_package(
                        &bytes,
                        &entry.publisher,
                        &entry.sha256,
                        "two",
                        Some(&preview.approval_token),
                        1
                    )
                    .is_err()
            );
            store
                .registry_package(
                    &bytes,
                    &entry.publisher,
                    &entry.sha256,
                    "one",
                    Some(&preview.approval_token),
                    1,
                )
                .unwrap();
            assert!(
                store
                    .registry_package(
                        &bytes,
                        &entry.publisher,
                        &entry.sha256,
                        "one",
                        Some(&preview.approval_token),
                        1
                    )
                    .is_err()
            );
            let installed = store.list_registered_plugins().unwrap().pop().unwrap();
            vapor_app_core::TsPluginEngine::new()
                .register_installed_plugin(&installed)
                .unwrap();
            selector.sha256 = "00".repeat(32);
            assert!(verify(entry, &selector, &bytes).is_err());
            let mut wrong = installed;
            wrong.permissions.storage = !wrong.permissions.storage;
            assert!(
                vapor_app_core::TsPluginEngine::new()
                    .register_installed_plugin(&wrong)
                    .is_err()
            );
        }
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    use axum::{
        Router,
        extract::Path as UriPath,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    #[tokio::test]
    async fn official_and_paired_packages_are_verified_before_export() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../registry");
        let index_bytes = std::fs::read(root.join("index.json")).unwrap();
        let mut releases = parse_index(&index_bytes).unwrap().packages;
        let release_count = releases.len();
        let entry = releases.remove(0);
        let files = root.join("blobs");
        let app = Router::new()
            .route(
                "/index.json",
                get(move |headers: HeaderMap| async move {
                    assert!(headers.get("authorization").is_none());
                    index_bytes
                }),
            )
            .route(
                "/blobs/{file}",
                get(move |UriPath(file): UriPath<String>| {
                    let path = files.join(file);
                    async move { std::fs::read(path).map_err(|_| StatusCode::NOT_FOUND) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Transport::new(&origin, "").unwrap();
        let path = std::env::temp_dir().join(format!(
            "vapor-registry-http-{}-{}",
            std::process::id(),
            vapord::DaemonState::now_secs()
        ));
        let job = |action: &str, token: Option<String>| Request {
            host: "fixture".into(),
            database: Some(path.clone()),
            action: action.into(),
            selector: Some(Selector {
                id: entry.id.clone(),
                version: entry.version.clone(),
                sha256: entry.sha256.clone(),
                approve_permissions: token.is_some(),
                approval_token: token,
            }),
        };
        let list = exchange(&client, job("list", None)).await.unwrap();
        assert_eq!(list["packages"].as_array().unwrap().len(), release_count);
        let preview = exchange(&client, job("preview", None)).await.unwrap();
        let token = preview["approval_token"].as_str().unwrap().to_owned();
        assert_eq!(
            exchange(&client, job("blob", None)).await.unwrap_err().0,
            404
        );
        exchange(&client, job("install", Some(token.clone())))
            .await
            .unwrap();
        assert_eq!(
            exchange(&client, job("install", Some(token)))
                .await
                .unwrap_err()
                .0,
            409
        );
        let exported = exchange(&client, job("blob", None)).await.unwrap();
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(exported["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(vapor_store::hex_encode(&Sha256::digest(&raw)), entry.sha256);
        // A paired client may know a digest without being allowed to promote the package.
        let db = VaporStore::open(&path, "fixture").unwrap();
        let (key, publisher) = vapor_store::generate_ed25519_keypair().unwrap();
        let source = "export default definePlugin({id:'private/plugin'});";
        let permissions = Default::default();
        let signature = vapor_store::sign_plugin_bundle(
            &key,
            "private/plugin",
            "1.0.0",
            source.as_bytes(),
            &permissions,
        )
        .unwrap();
        let bundle = SignedPackage {
            id: "private/plugin".into(),
            version: "1.0.0".into(),
            source: source.into(),
            signature,
            permissions,
        };
        let raw = serde_json::to_vec(&bundle).unwrap();
        let staged = db.stage_signed_package(&raw, &publisher).unwrap();
        let digest = staged["sha256"].as_str().unwrap().to_owned();
        let preview = db
            .registry_package(&raw, &publisher, &digest, "fixture", None, 1)
            .unwrap();
        assert!(db.shareable_registry_blob(&digest).unwrap().is_none());
        assert!(
            !db.shareable_registry_index()
                .unwrap()
                .iter()
                .any(|v| v["id"] == bundle.id)
        );
        for action in ["preview", "install", "blob"] {
            let mut remote = job(action, Some(preview.approval_token.clone()));
            remote.selector = Some(Selector {
                id: bundle.id.clone(),
                version: bundle.version.clone(),
                sha256: digest.clone(),
                approve_permissions: true,
                approval_token: Some(preview.approval_token.clone()),
            });
            assert_eq!(exchange(&client, remote).await.unwrap_err().0, 404);
        }
        assert!(
            !db.list_registered_plugins()
                .unwrap()
                .iter()
                .any(|p| p.plugin_id == bundle.id)
        );
        drop(db);
        server.abort();
        std::fs::remove_file(path).unwrap();
    }
}
