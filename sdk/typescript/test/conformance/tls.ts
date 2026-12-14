// What a case with `tls` needs: a CA the runner makes, the server's
// certificate signed by it, and the client's root store, which stands in for
// the platform's. A `fetch` client has no root store of its own, so the
// runner sets the process's default one, the way Node allows, for the case.

import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getCACertificates, setDefaultCACertificates } from "node:tls";
import type { JsonObject } from "./case.js";

export interface ServerTls {
  readonly key: string;
  readonly cert: string;
  readonly alpn: string[];
}

/** A CA and a certificate for the server, made with the `openssl` command. */
export function makeTls(spec: JsonObject): { server: ServerTls; rootStore: string[] } {
  const dir = mkdtempSync(join(tmpdir(), "aura-sdk-tls-"));
  try {
    const openssl = (...args: string[]) => execFileSync("openssl", args, { cwd: dir, stdio: "pipe" });
    const makeCa = (name: string) =>
      openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "1",
        "-subj", `/CN=${name}`, "-keyout", `${name}.key`, "-out", `${name}.pem`,
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign");
    makeCa("ca");
    const name = typeof spec["certificate_name"] === "string" ? spec["certificate_name"] : "127.0.0.1";
    const altName = /^[0-9.]+$/.test(name) ? `IP:${name}` : `DNS:${name}`;
    openssl("req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-subj", `/CN=${name}`,
      "-keyout", "server.key", "-out", "server.csr");
    writeFileSync(join(dir, "server.ext"), `subjectAltName=${altName}\nextendedKeyUsage=serverAuth\n`);
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
      "-days", "1", "-extfile", "server.ext", "-out", "server.pem");
    let rootStore: string[];
    switch (spec["root_store"]) {
      case "trusted":
        rootStore = [readFileSync(join(dir, "ca.pem"), "utf8")];
        break;
      case "untrusted":
        makeCa("other");
        rootStore = [readFileSync(join(dir, "other.pem"), "utf8")];
        break;
      default:
        rootStore = [];
    }
    const alpn = Array.isArray(spec["alpn"]) ? (spec["alpn"] as string[]) : ["h2", "http/1.1"];
    return {
      server: { key: readFileSync(join(dir, "server.key"), "utf8"), cert: readFileSync(join(dir, "server.pem"), "utf8"), alpn },
      rootStore,
    };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

/** Sets the process's root store for a case, and gives what puts the platform's back. */
export function useRootStore(certificates: string[]): () => void {
  const platform = getCACertificates("default");
  setDefaultCACertificates(certificates);
  return () => setDefaultCACertificates(platform);
}
