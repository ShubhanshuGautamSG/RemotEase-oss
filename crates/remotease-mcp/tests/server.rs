use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_mcp::McpServer;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs, Registry,
};
use remotease_secrets::{SecretKind, SecretStore, SecretString};
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::service::{RoleClient, RunningService};
use rmcp::{RoleServer, ServiceExt};
use serde_json::{Value, json};

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "x": true },
                "required": ["x"]
            }),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

struct HumanOnly;

#[async_trait]
impl Capability for HumanOnly {
    fn name(&self) -> &'static str {
        "admin.only"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"ok": true}))
    }
}

/// Returns a stored secret's *ref* — the same shape real capabilities
/// hand back. The agent must see the ref verbatim, never the material.
struct RefEcho {
    secret_ref: String,
}

#[async_trait]
impl Capability for RefEcho {
    fn name(&self) -> &'static str {
        "secrets.ref"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"secret_ref": self.secret_ref}))
    }
}

const SECRET_MATERIAL: &str = "0p3n-s3s4m3-SECRET-MATERIAL-do-not-leak";

async fn services(dir: &Path) -> (Registry, Inventory, String) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let dir = dir.to_path_buf();
    let (secrets, secret_ref) = tokio::task::spawn_blocking(move || {
        let store = SecretStore::open(&dir, &SecretString::from("pw".to_owned()))?;
        let r = store.put(SecretKind::Token, SECRET_MATERIAL.as_bytes())?;
        Ok::<_, remotease_secrets::SecretsError>((store, r.to_string()))
    })
    .await
    .unwrap()
    .unwrap();
    let registry = Registry::new(inventory.clone(), Arc::new(secrets), Arc::new(NoopJobs));
    (registry, inventory, secret_ref)
}

/// Stand up the real MCP server + an rmcp client on an in-memory duplex.
/// Returns the running client and the server's join handle.
async fn connect(
    registry: &Registry,
    inventory: &Inventory,
) -> (RunningService<RoleClient, ()>, tokio::task::JoinHandle<()>) {
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = McpServer::new(registry.clone(), inventory.clone());
    let server_task = tokio::spawn(async move {
        let service = <McpServer as ServiceExt<RoleServer>>::serve(server, server_transport)
            .await
            .unwrap();
        service.waiting().await.unwrap();
    });
    let client = ().serve(client_transport).await.unwrap();
    (client, server_task)
}

fn args(map: serde_json::Map<String, Value>) -> JsonObject {
    map
}

#[tokio::test]
async fn agent_tool_list_hides_human_only_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv, _r) = services(dir.path()).await;
    reg.register(Arc::new(Echo));
    reg.register(Arc::new(HumanOnly));
    let (client, server_task) = connect(&reg, &inv).await;

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"echo"), "tools: {names:?}");
    assert!(
        !names.contains(&"admin.only"),
        "human_only capability leaked into agent tool list: {names:?}"
    );
    // Tool descriptions come from the capability meta.
    let echo_tool = tools.iter().find(|t| t.name == "echo").unwrap();
    assert!(echo_tool.description.is_some());

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn tools_list_carries_cache_hints_modern_clients_require() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv, _r) = services(dir.path()).await;
    reg.register(Arc::new(Echo));
    let (client, server_task) = connect(&reg, &inv).await;

    // Claude Code rejects a tools/list result without ttlMs/cacheScope and
    // silently drops every tool, so pin both hints on the wire.
    let page = client.list_tools(None).await.unwrap();
    let wire = serde_json::to_value(&page).unwrap();
    assert_eq!(wire["ttlMs"], json!(0), "wire: {wire}");
    assert_eq!(wire["cacheScope"], json!("private"), "wire: {wire}");

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn tool_call_invokes_capability_as_agent_actor() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv, _r) = services(dir.path()).await;
    reg.register(Arc::new(Echo));
    let (client, server_task) = connect(&reg, &inv).await;

    let mut arguments = serde_json::Map::new();
    arguments.insert("x".to_string(), json!({"k": 1}));
    let result = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(args(arguments)))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(false), "result: {result:?}");
    assert_eq!(result.structured_content, Some(json!({"x": {"k": 1}})));

    // The audit row attributes the call to an agent session, not a human.
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT actor, capability, outcome FROM audit ORDER BY id")
            .fetch_all(inv.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].0.starts_with("agent:"),
        "audit actor was {}",
        rows[0].0
    );
    assert_eq!(rows[0].1, "echo");
    assert_eq!(rows[0].2, "ok");

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn secret_refs_pass_through_but_material_never_does() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv, secret_ref) = services(dir.path()).await;
    reg.register(Arc::new(RefEcho {
        secret_ref: secret_ref.clone(),
    }));
    let (client, server_task) = connect(&reg, &inv).await;

    let result = client
        .call_tool(CallToolRequestParams::new("secrets.ref"))
        .await
        .unwrap();

    assert_eq!(result.is_error, Some(false), "result: {result:?}");
    // The opaque ref survives the round trip verbatim…
    let wire = serde_json::to_string(&result).unwrap();
    assert!(wire.contains(&secret_ref), "missing ref in {wire}");
    // …while no byte of the resolved material appears anywhere on the wire.
    assert!(
        !wire.contains(SECRET_MATERIAL),
        "secret material leaked into tool response: {wire}"
    );

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn calling_human_only_tool_directly_is_denied_and_audited() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv, _r) = services(dir.path()).await;
    reg.register(Arc::new(HumanOnly));
    let (client, server_task) = connect(&reg, &inv).await;

    let result = client
        .call_tool(CallToolRequestParams::new("admin.only"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true), "result: {result:?}");

    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT actor, outcome FROM audit ORDER BY id")
            .fetch_all(inv.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].0.starts_with("agent:"));
    assert!(rows[0].1.starts_with("error:"), "outcome: {}", rows[0].1);

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}
