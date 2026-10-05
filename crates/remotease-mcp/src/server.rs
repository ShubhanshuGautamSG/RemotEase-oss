use std::sync::Arc;

use remotease_inventory::Inventory;
use remotease_registry::{Actor, CapabilityError, CapabilityMeta, Registry};

use crate::client::PlatformClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Map, Value, json};

/// Where tool calls execute.
enum Spine {
    /// A registry opened in this process — unit tests, and the fallback
    /// `remotease mcp` takes when no `serve` answers its probe.
    Local(Registry),
    /// The running `serve`: every tool call is forwarded over its loopback
    /// API so a submitted job runs in the runner `POST /api/jobs/{id}/approve`
    /// and `/ws/jobs/{id}` share (spec §7.1 agent parity).
    Bridged(PlatformClient),
}

/// MCP server over the capability spine. One instance = one agent
/// session: `session_id` is generated per server and stamped on every
/// capability invoke as `Actor::Agent(session_id)` — in bridged mode it is
/// the client's forwarded session id, so audit rows attribute the calls
/// to this connection either way.
pub struct McpServer {
    spine: Spine,
    session_id: String,
}

impl McpServer {
    /// `inventory` is accepted for interface parity with the other platform
    /// services (and future resource/prompt surfaces); capabilities already
    /// reach it through `CallCtx`, so nothing here needs it yet.
    pub fn new(registry: Registry, _inventory: Inventory) -> Self {
        Self {
            spine: Spine::Local(registry),
            session_id: ulid::Ulid::new().to_string(),
        }
    }

    /// Bridge to the `serve` `client` points at: `tools/list` and
    /// `tools/call` forward over its loopback API. The client's session id
    /// becomes this server's agent identity.
    pub fn bridged(client: PlatformClient) -> Self {
        Self {
            session_id: client.session_id().to_string(),
            spine: Spine::Bridged(client),
        }
    }

    /// Serve on stdio — the primary transport (spawned agent CLIs attach
    /// directly). Runs until the client disconnects.
    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        let service = self
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| anyhow::anyhow!("mcp initialize failed: {e}"))?;
        service.waiting().await?;
        Ok(())
    }

    /// The MCP session id stamped on every capability invoke.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn actor(&self) -> Actor {
        Actor::Agent(self.session_id.clone())
    }

    async fn capabilities(&self) -> Result<Vec<CapabilityMeta>, CapabilityError> {
        match &self.spine {
            Spine::Local(registry) => Ok(registry.list(&self.actor())),
            Spine::Bridged(client) => client.capabilities().await,
        }
    }

    async fn invoke(&self, name: &str, input: Value) -> Result<Value, CapabilityError> {
        match &self.spine {
            Spine::Local(registry) => registry.invoke(self.actor(), name, input).await,
            Spine::Bridged(client) => client.invoke(name, input).await,
        }
    }
}

fn tool_for(meta: CapabilityMeta) -> Tool {
    let input_schema = match meta.schema.input {
        Value::Object(map) => map,
        // MCP tool input schemas are always objects; a non-object schema
        // (e.g. `true`) becomes an unconstrained object.
        _ => Map::from_iter([("type".to_string(), json!("object"))]),
    };

    let mut description = format!("Remotease capability `{}`", meta.name);
    if meta.flags.destructive {
        description.push_str(" (destructive: executes inside an approval-gated job)");
    }
    if meta.flags.long_running {
        description.push_str(" (long-running)");
    }

    Tool::new_with_raw(meta.name, Some(description.into()), Arc::new(input_schema))
        .with_annotations(ToolAnnotations::new().destructive(meta.flags.destructive))
}

impl ServerHandler for McpServer {
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let metas = self
            .capabilities()
            .await
            .map_err(|e| ErrorData::new(ErrorCode::INTERNAL_ERROR, e.to_string(), None))?;
        Ok(ListToolsResult {
            tools: metas.into_iter().map(tool_for).collect(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let input = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| json!({}));
        match self.invoke(request.name.as_ref(), input).await {
            Ok(output) => Ok(CallToolResult::structured(output).into()),
            // Unroutable request — a JSON-RPC protocol error, not tool output.
            Err(CapabilityError::NotFound(_)) => Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                format!("unknown tool: {}", request.name),
                None,
            )),
            // The capability ran and failed; the caller should see why.
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "{}: {e}",
                e.code()
            ))])
            .into()),
        }
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Remotease platform capabilities, exposed 1:1 as MCP tools. \
                 Every call is audited under your agent session id. \
                 Destructive capabilities run inside approval-gated jobs; \
                 a human approves before execution.",
        )
    }
}
