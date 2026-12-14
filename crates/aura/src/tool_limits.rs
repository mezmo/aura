//! Tool limits: the most calls one run may make to the tools a pattern
//! matches, from the agent's `[agent.tool_limits]`.
//!
//! A [`ToolLimitLayer`] counts each call to a limited tool as it reaches the
//! tool's [`MiddlewareStack`](crate::tool_middleware::MiddlewareStack), on
//! the run the call belongs to, and refuses the calls past a limit with a
//! tool error the model reads, so the run goes on. The count lives on the
//! run's [`RunContext`](crate::run_context::RunContext), which an
//! orchestration worker's context shares with its run, so every worker of
//! one run spends the same count.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};

use aura_config::{ToolLimit, ToolLimits};
use rig::tool::ToolError;
use serde_json::Value;

use crate::run_context::BoundRun;
use crate::tool_middleware::ToolMiddleware;
use crate::tool_wrapper::ToolCallContext;

/// The calls a run has made to tools under each tool limit, by the limit's
/// pattern.
#[derive(Debug, Default)]
pub struct CallsPerToolLimit(Mutex<HashMap<String, u32>>);

impl CallsPerToolLimit {
    /// Counts one call against each of `limits`, and gives back the first of
    /// them the call goes past. A call counts whether it runs or is refused,
    /// so the count is the number of calls the model asked for.
    fn count_call<'a>(&self, limits: &[&'a ToolLimit]) -> Option<&'a ToolLimit> {
        let mut calls = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut spent = None;
        for limit in limits {
            let made = calls.entry(limit.pattern.as_str().to_owned()).or_default();
            *made = made.saturating_add(1);
            if spent.is_none() && *made > limit.calls_per_run.get() {
                spent = Some(*limit);
            }
        }
        spent
    }

    /// The calls the run has made to tools under the limit written as
    /// `pattern`.
    pub fn calls_under(&self, pattern: &str) -> u32 {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(pattern)
            .copied()
            .unwrap_or(0)
    }
}

/// A call past a tool limit, as the model reads it.
#[derive(Debug, thiserror::Error)]
#[error(
    "`{tool}` was not called: tool limit `{pattern}` allows {} per run, and this run has used them",
    calls_in_words(*calls_per_run)
)]
pub struct ToolLimitReached {
    pub tool: String,
    pub pattern: String,
    pub calls_per_run: NonZeroU32,
}

fn calls_in_words(calls: NonZeroU32) -> String {
    match calls.get() {
        1 => "1 call".to_owned(),
        n => format!("{n} calls"),
    }
}

/// A call made outside any run, which has no count to spend.
#[derive(Debug, thiserror::Error)]
#[error("`{tool}` was not called: it has a tool limit, and the call belongs to no run")]
struct NoRunToCount {
    tool: String,
}

/// The layer that holds a run's calls to its limited tools to the agent's
/// tool limits.
pub struct ToolLimitLayer {
    limits: ToolLimits,
    run: Arc<BoundRun>,
}

impl ToolLimitLayer {
    /// The layer for an agent with `limits`, counting on the run `run`
    /// holds. `None` for an agent with no limits, so its tools run through
    /// nothing new.
    pub fn for_agent(limits: &ToolLimits, run: &Arc<BoundRun>) -> Option<Arc<dyn ToolMiddleware>> {
        if limits.is_empty() {
            return None;
        }
        Some(Arc::new(Self {
            limits: limits.clone(),
            run: Arc::clone(run),
        }))
    }
}

#[async_trait::async_trait]
impl ToolMiddleware for ToolLimitLayer {
    /// Counts the call in validation, before any layer's `call` runs, so a
    /// call another layer goes on to refuse is counted too, and a refused
    /// call reaches neither the HITL gate nor the tool.
    fn validate_args(
        &self,
        _args: &Value,
        _extracted: Option<&Value>,
        ctx: &ToolCallContext,
    ) -> Result<(), ToolError> {
        let limits: Vec<&ToolLimit> = self
            .limits
            .matching(ctx.tool_namespace.as_deref(), &ctx.tool_name)
            .collect();
        if limits.is_empty() {
            return Ok(());
        }
        let Some(run) = self.run.get() else {
            tracing::warn!(
                tool = %ctx.tool_name,
                "a call to a limited tool belongs to no run, so it is refused"
            );
            return Err(ToolError::ToolCallError(Box::new(NoRunToCount {
                tool: ctx.tool_name.clone(),
            })));
        };
        match run.calls_per_tool_limit().count_call(&limits) {
            None => Ok(()),
            Some(spent) => Err(ToolError::ToolCallError(Box::new(ToolLimitReached {
                tool: ctx.tool_name.clone(),
                pattern: spent.pattern.as_str().to_owned(),
                calls_per_run: spent.calls_per_run,
            }))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_context::{RunContext, named_run_id};
    use crate::tool_middleware::{MiddlewareStack, MiddlewareTool};
    use rig::tool::Tool as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn limits(toml: &str) -> ToolLimits {
        #[derive(serde::Deserialize)]
        struct Table {
            tool_limits: ToolLimits,
        }
        toml::from_str::<Table>(&format!("[tool_limits]\n{toml}"))
            .expect("the limits parse")
            .tool_limits
    }

    /// A tool that counts the times it ran.
    #[derive(Clone)]
    struct CountingTool {
        name: &'static str,
        runs: Arc<AtomicUsize>,
    }

    impl rig::tool::Tool for CountingTool {
        const NAME: &'static str = "counting_tool";
        type Error = ToolError;
        type Args = Value;
        type Output = String;

        fn name(&self) -> String {
            self.name.to_owned()
        }

        async fn definition(&self, _prompt: String) -> rig::completion::ToolDefinition {
            rig::completion::ToolDefinition {
                name: self.name.to_owned(),
                description: "counts its runs".to_owned(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
            }
        }

        async fn call(&self, _args: Value) -> Result<String, ToolError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok("ran".to_owned())
        }
    }

    /// `tool` behind the limit layer for `limits`, as an MCP tool of
    /// `namespace` when one is given, on a bound run.
    fn limited(
        limits: &ToolLimits,
        tool: CountingTool,
        namespace: Option<&'static str>,
        run: &Arc<BoundRun>,
    ) -> MiddlewareTool<CountingTool> {
        let layer = ToolLimitLayer::for_agent(limits, run).expect("the agent has limits");
        let name = tool.name;
        MiddlewareTool::new(tool, MiddlewareStack::new(vec![layer])).with_context_factory(
            move |_| {
                let mut ctx = ToolCallContext::new(name);
                ctx.tool_namespace = namespace.map(str::to_owned);
                ctx
            },
        )
    }

    fn bound_run(name: &str) -> (Arc<BoundRun>, Arc<RunContext>) {
        let context = RunContext::detached(named_run_id(name));
        (Arc::new(BoundRun::holding(Arc::clone(&context))), context)
    }

    #[tokio::test]
    async fn the_calls_up_to_a_limit_run_and_the_next_is_refused_naming_the_limit() {
        let (run, context) = bound_run("limit_reached");
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = limited(
            &limits("\"look*\" = 2"),
            CountingTool {
                name: "lookup",
                runs: Arc::clone(&runs),
            },
            None,
            &run,
        );

        tool.call(serde_json::json!({})).await.expect("call 1 runs");
        tool.call(serde_json::json!({})).await.expect("call 2 runs");
        let refused = tool
            .call(serde_json::json!({}))
            .await
            .expect_err("call 3 is past the limit");

        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let message = refused.to_string();
        assert!(message.contains("`lookup` was not called"), "{message}");
        assert!(message.contains("`look*`"), "{message}");
        assert!(message.contains("2 calls per run"), "{message}");
        assert_eq!(context.calls_per_tool_limit().calls_under("look*"), 3);
    }

    #[tokio::test]
    async fn a_tool_no_limit_matches_is_not_counted() {
        let (run, context) = bound_run("unlimited");
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = limited(
            &limits("lookup = 1"),
            CountingTool {
                name: "search",
                runs: Arc::clone(&runs),
            },
            None,
            &run,
        );

        for _ in 0..3 {
            tool.call(serde_json::json!({})).await.expect("search runs");
        }

        assert_eq!(runs.load(Ordering::SeqCst), 3);
        assert_eq!(context.calls_per_tool_limit().calls_under("lookup"), 0);
    }

    #[tokio::test]
    async fn a_server_scoped_limit_covers_only_that_servers_tool() {
        let (run, context) = bound_run("server_scoped");
        let limits = limits("\"github:*\" = 1");
        let github_runs = Arc::new(AtomicUsize::new(0));
        let github = limited(
            &limits,
            CountingTool {
                name: "list_repos",
                runs: Arc::clone(&github_runs),
            },
            Some("github"),
            &run,
        );
        let gitlab_runs = Arc::new(AtomicUsize::new(0));
        let gitlab = limited(
            &limits,
            CountingTool {
                name: "list_repos",
                runs: Arc::clone(&gitlab_runs),
            },
            Some("gitlab"),
            &run,
        );

        github
            .call(serde_json::json!({}))
            .await
            .expect("github runs once");
        github
            .call(serde_json::json!({}))
            .await
            .expect_err("github's second call is past the limit");
        gitlab
            .call(serde_json::json!({}))
            .await
            .expect("gitlab runs");
        gitlab
            .call(serde_json::json!({}))
            .await
            .expect("gitlab runs again");

        assert_eq!(github_runs.load(Ordering::SeqCst), 1);
        assert_eq!(gitlab_runs.load(Ordering::SeqCst), 2);
        assert_eq!(context.calls_per_tool_limit().calls_under("github:*"), 2);
    }

    /// A tool under two limits is refused once either is spent, and each
    /// call counts against both.
    #[tokio::test]
    async fn a_tool_under_two_limits_is_refused_when_either_is_spent() {
        let (run, context) = bound_run("two_limits");
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = limited(
            &limits("lookup = 3\n\"look*\" = 1"),
            CountingTool {
                name: "lookup",
                runs: Arc::clone(&runs),
            },
            None,
            &run,
        );

        tool.call(serde_json::json!({})).await.expect("call 1 runs");
        let refused = tool
            .call(serde_json::json!({}))
            .await
            .expect_err("`look*` is spent");

        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(refused.to_string().contains("`look*`"), "{refused}");
        let calls = context.calls_per_tool_limit();
        assert_eq!(
            (calls.calls_under("lookup"), calls.calls_under("look*")),
            (2, 2)
        );
    }

    #[tokio::test]
    async fn a_call_to_a_limited_tool_outside_any_run_is_refused() {
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = limited(
            &limits("lookup = 5"),
            CountingTool {
                name: "lookup",
                runs: Arc::clone(&runs),
            },
            None,
            &Arc::new(BoundRun::default()),
        );

        tool.call(serde_json::json!({}))
            .await
            .expect_err("there is no run to count the call on");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_agent_with_no_limits_gets_no_layer() {
        assert!(
            ToolLimitLayer::for_agent(&ToolLimits::default(), &Arc::new(BoundRun::default()))
                .is_none()
        );
    }
}
