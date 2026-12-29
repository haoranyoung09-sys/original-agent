//! Unified Anthropic tool wrappers driven by `tool_dispatch::tool_specs()`.

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use claudius::{
    Agent, Anthropic, IntermediateToolResult, Tool, ToolCallback, ToolParam, ToolResult,
    ToolResultBlock, ToolResultBlockContent, ToolUnionParam, ToolUseBlock,
};

use crate::tool_dispatch::{dispatch_with_status, tool_specs, ToolSpec};

pub use crate::shell::set_shell_enabled;

/// Shared workspace root for all tools.
#[derive(Clone)]
pub struct ToolCtx {
    pub root: Arc<PathBuf>,
}

/// Build all Anthropic `Tool` wrappers from the unified `tool_dispatch` registry.
pub fn all_tools<A: Agent>(ctx: &ToolCtx) -> Vec<Arc<dyn Tool<A>>> {
    tool_specs()
        .into_iter()
        .map(|spec| {
            Arc::new(UnifiedTool {
                ctx: ctx.clone(),
                spec,
            }) as Arc<dyn Tool<A>>
        })
        .collect()
}

struct UnifiedTool {
    ctx: ToolCtx,
    spec: ToolSpec,
}

fn wrap_result(tool_use_id: &str, text: String, ok: bool) -> Box<dyn IntermediateToolResult> {
    crate::tool_display::finish(tool_use_id, ok);
    let block = ToolResultBlock {
        tool_use_id: tool_use_id.to_string(),
        content: Some(ToolResultBlockContent::String(text)),
        is_error: if ok { None } else { Some(true) },
        cache_control: None,
    };
    if ok {
        Box::new(ControlFlow::Continue(Ok(block)))
    } else {
        Box::new(ControlFlow::Continue(Err(block)))
    }
}

fn downcast_tool_result(intermediate: Box<dyn IntermediateToolResult>) -> ToolResult {
    match intermediate.as_any().downcast_ref::<ToolResult>() {
        Some(v) => v.clone(),
        None => ControlFlow::Break(claudius::Error::unknown(
            "intermediate tool result fails to deserialize",
        )),
    }
}

#[async_trait]
impl<A: Agent> ToolCallback<A> for UnifiedTool {
    async fn compute_tool_result(
        &self,
        _client: &Anthropic,
        _agent: &A,
        tool_use: &ToolUseBlock,
    ) -> Box<dyn IntermediateToolResult> {
        crate::tool_display::start(&tool_use.id, &tool_use.name, &tool_use.input);
        let root = self.ctx.root.as_path().to_path_buf();
        let name = self.spec.name.to_string();
        let input = tool_use.input.clone();
        let (text, ok) =
            tokio::task::spawn_blocking(move || dispatch_with_status(&name, &input, &root))
                .await
                .unwrap_or_else(|e| (format!("tool join error: {e}"), false));
        wrap_result(&tool_use.id, text, ok)
    }

    async fn apply_tool_result(
        &self,
        _client: &Anthropic,
        _agent: &mut A,
        _tool_use: &ToolUseBlock,
        intermediate: Box<dyn IntermediateToolResult>,
    ) -> ToolResult {
        downcast_tool_result(intermediate)
    }
}

impl<A: Agent> Tool<A> for UnifiedTool {
    fn name(&self) -> String {
        self.spec.name.to_string()
    }

    fn callback(&self) -> Box<dyn ToolCallback<A> + '_> {
        Box::new(UnifiedTool {
            ctx: self.ctx.clone(),
            spec: self.spec.clone(),
        })
    }

    fn to_param(&self) -> ToolUnionParam {
        ToolUnionParam::CustomTool(
            ToolParam::new(self.spec.name.to_string(), self.spec.parameters.clone())
                .with_description(self.spec.description.to_string()),
        )
    }
}
