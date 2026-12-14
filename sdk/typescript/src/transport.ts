// The generated client and what the SDK reads off its errors.

import { Code, ConnectError, type Client } from "@connectrpc/connect";
import { ErrorDetailSchema, type RuntimeService } from "./gen/aura/runtime/v1/runtime_pb.js";
import { TransportError } from "./errors.js";

/** The contract's calls. */
export type Rpc = Client<typeof RuntimeService>;

const CODE_NAMES: Record<Code, string> = {
  [Code.Canceled]: "canceled",
  [Code.Unknown]: "unknown",
  [Code.InvalidArgument]: "invalid_argument",
  [Code.DeadlineExceeded]: "deadline_exceeded",
  [Code.NotFound]: "not_found",
  [Code.AlreadyExists]: "already_exists",
  [Code.PermissionDenied]: "permission_denied",
  [Code.ResourceExhausted]: "resource_exhausted",
  [Code.FailedPrecondition]: "failed_precondition",
  [Code.Aborted]: "aborted",
  [Code.OutOfRange]: "out_of_range",
  [Code.Unimplemented]: "unimplemented",
  [Code.Internal]: "internal",
  [Code.Unavailable]: "unavailable",
  [Code.DataLoss]: "data_loss",
  [Code.Unauthenticated]: "unauthenticated",
};

/** A code's name as Connect writes it, such as `failed_precondition`. */
export function codeName(code: Code): string {
  return CODE_NAMES[code];
}

/**
 * Whether a call failed before AURA answered it: the fetch itself failed,
 * which the Connect client keeps as the error's cause. An answer from AURA,
 * a refusal included, has no cause.
 */
export function neverReachedAura(error: ConnectError): boolean {
  return error.cause !== undefined && !(error.cause instanceof ConnectError);
}

/** The `ErrorDetail.type` word a refusal carries, if any (B7.7). */
export function refusalWord(error: ConnectError): string | undefined {
  return error.findDetails(ErrorDetailSchema)[0]?.type;
}

/**
 * A call that failed as a transport error. It keeps none of AURA's words
 * (B19.4): a call that never reached AURA keeps the platform's words for
 * why, and any other keeps the name of its code.
 */
export function transportError(error: ConnectError): TransportError {
  if (neverReachedAura(error)) {
    const cause = error.cause;
    const why = cause instanceof Error ? describeCause(cause) : String(cause);
    return TransportError.unreached(why);
  }
  return TransportError.unexpectedResponse(`a call failed with the code ${codeName(error.code)}`);
}

/**
 * An error's message and its causes' messages, which the platform wrote.
 * A TLS failure is kept as the name of its kind alone (B25.4): its message
 * can hold the names on AURA's certificate, which AURA chose (B19.4).
 */
function describeCause(error: Error): string {
  const words: string[] = [];
  let next: unknown = error;
  while (next instanceof Error) {
    const tlsKind = tlsFailureKind(next);
    if (tlsKind !== undefined) {
      words.push(tlsKind);
      break;
    }
    words.push(next.message);
    next = next.cause;
  }
  return words.join(": ");
}

/** The kind of each TLS failure the platform names by its code, as the Rust SDK names it. */
const TLS_FAILURE_KINDS: Readonly<Record<string, string>> = {
  ERR_TLS_CERT_ALTNAME_INVALID: "invalid certificate: not valid for name",
  UNABLE_TO_GET_ISSUER_CERT: "invalid certificate: unknown issuer",
  UNABLE_TO_GET_ISSUER_CERT_LOCALLY: "invalid certificate: unknown issuer",
  UNABLE_TO_VERIFY_LEAF_SIGNATURE: "invalid certificate: unknown issuer",
  SELF_SIGNED_CERT_IN_CHAIN: "invalid certificate: unknown issuer",
  DEPTH_ZERO_SELF_SIGNED_CERT: "invalid certificate: unknown issuer",
  CERT_UNTRUSTED: "invalid certificate: unknown issuer",
  CERT_HAS_EXPIRED: "invalid certificate: expired",
  CERT_NOT_YET_VALID: "invalid certificate: not valid yet",
  CERT_REVOKED: "invalid certificate: revoked",
  CERT_SIGNATURE_FAILURE: "invalid certificate: bad signature",
  INVALID_PURPOSE: "invalid certificate: invalid purpose",
};

/**
 * The kind of a TLS failure, read off the `code` a platform's error carries
 * (Node's names an OpenSSL check or starts `ERR_TLS_` or `ERR_SSL_`), or
 * none for an error that is not one. A `fetch` that names no code, as a
 * browser's does, keeps no words of the certificate to begin with.
 */
function tlsFailureKind(error: Error): string | undefined {
  const code = (error as { code?: unknown }).code;
  if (typeof code !== "string") {
    return undefined;
  }
  const kind = TLS_FAILURE_KINDS[code];
  if (kind !== undefined) {
    return kind;
  }
  if (code.startsWith("ERR_TLS_") || code.startsWith("ERR_SSL_") || /^(CERT|UNABLE_TO)_/.test(code)) {
    return `a TLS failure of another kind (${code})`;
  }
  return undefined;
}
