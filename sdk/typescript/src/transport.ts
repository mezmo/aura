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

/** An error's message and its causes' messages, which the platform wrote. */
function describeCause(error: Error): string {
  const words = [error.message];
  let next: unknown = error.cause;
  while (next instanceof Error) {
    words.push(next.message);
    next = next.cause;
  }
  return words.join(": ");
}
