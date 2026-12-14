// The AURA SDK: the generated client of AURA's runtime contract, and the
// behaviour every SDK port shares, from crates/aura-sdk/BEHAVIOUR.md.
//
// A module whose exports include functions that read a secret whole, for
// the SDK to send, is exported here by name, so those functions stay inside
// the SDK (B19, B31.2).

export * from "./errors.js";
export * from "./ids.js";
export * from "./labels.js";
export * from "./idempotency.js";
export { BearerToken, ExtraHeader, RESERVED_HEADERS } from "./headers.js";
export { McpServer, McpServerName, McpServers, McpServerUrl, McpToolName, SecretHeaders } from "./mcp.js";
export { ClientTool, ClientToolCall, ClientToolResult, ClientTools } from "./client-tools.js";
export {
  Conversation,
  History,
  Instructions,
  type KeyOrigin,
  type LivenessPolicy,
  Message,
  MessageAuthor,
  Prompt,
  RunTimeout,
  SessionTarget,
  StartRun,
  type WhenBusy,
} from "./start.js";
export * from "./run.js";
export * from "./events.js";
export * from "./clock.js";
export { ClaimToken } from "./claim.js";
export * from "./reply.js";
export * from "./session.js";
export * from "./watch.js";
export { Aura, AuraBuilder, BaseUrl, FollowRun, type Protocol, type ReplyOutcome } from "./client.js";
export { RunListing } from "./listing.js";
export { Webhook, WebhookUrl, type Delivery } from "./webhook.js";
export * as webhook from "./webhook-namespace.js";
export { CONTRACT_VERSION } from "./gen/contract_version.js";
