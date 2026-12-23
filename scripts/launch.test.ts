import { describe, expect, test } from "bun:test";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import {
  buildLaunchEnv,
  formatHttpUrl,
  needsWebBuild,
  parseLaunchArgs,
  resolveConnectHost,
  resolveWorkspaceRoot,
} from "./launch.ts";

const WORKSPACE_ROOT = resolveWorkspaceRoot();
const LAUNCH_SCRIPT = path.join(WORKSPACE_ROOT, "scripts/launch.ts");

async function getFreePort(): Promise<number> {
  const { promise, resolve, reject } = Promise.withResolvers<number>();
  const srv = net.createServer();
  srv.once("error", reject);
  srv.listen(0, "127.0.0.1", () => {
    const addr = srv.address();
    if (!addr || typeof addr === "string") {
      srv.close();
      reject(new Error("Could not allocate free port"));
      return;
    }
    const { port } = addr;
    srv.close((err) => (err ? reject(err) : resolve(port)));
  });
  return promise;
}

async function waitForOutput(
  reader: ReadableStreamDefaultReader<Uint8Array>,
  pattern: RegExp,
  collected: { text: string },
): Promise<boolean> {
  const decoder = new TextDecoder();
  while (true) {
    if (pattern.test(collected.text)) return true;
    const result = await reader.read();
    if (result.done) return pattern.test(collected.text);
    collected.text += decoder.decode(result.value, { stream: true });
  }
}

describe("parseLaunchArgs", () => {
  test("parses defaults and all supported options", () => {
    expect(parseLaunchArgs([])).toEqual({
      dev: false,
      open: false,
      rebuild: false,
      noBuild: false,
      help: false,
    });

    expect(
      parseLaunchArgs([
        "--",
        "--dev",
        "--open",
        "--host",
        "0.0.0.0",
        "--port=4321",
        "--web-host=localhost",
        "--web-port",
        "5179",
      ]),
    ).toEqual({
      dev: true,
      open: true,
      rebuild: false,
      noBuild: false,
      help: false,
      host: "0.0.0.0",
      port: 4321,
      webHost: "localhost",
      webPort: 5179,
    });
  });

  test("rejects invalid ports, unknown flags, and conflicting build flags", () => {
    expect(() => parseLaunchArgs(["--port", "0"])).toThrow(/Invalid value for --port/);
    expect(() => parseLaunchArgs(["--web-port", "70000"])).toThrow(/Invalid value for --web-port/);
    expect(() => parseLaunchArgs(["--port", "abc"])).toThrow(/Invalid value for --port/);
    expect(() => parseLaunchArgs(["--host"])).toThrow(/Missing value for --host/);
    expect(() => parseLaunchArgs(["--unknown"])).toThrow(/Unknown option/);
    expect(() => parseLaunchArgs(["--rebuild", "--no-build"])).toThrow(/cannot be used together/);
  });
});

describe("host and env resolution", () => {
  test("maps wildcard bind hosts to loopback for local connections", () => {
    expect(resolveConnectHost("0.0.0.0")).toBe("127.0.0.1");
    expect(resolveConnectHost("::")).toBe("::1");
    expect(formatHttpUrl("0.0.0.0", 4310, "/api/health")).toBe("http://127.0.0.1:4310/api/health");
    expect(formatHttpUrl("::", 4310)).toBe("http://[::1]:4310");
  });

  test("loads workspace .env and lets CLI flags override .env and shell env", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "hs-launch-env-"));
    try {
      fs.writeFileSync(
        path.join(tmp, ".env"),
        "HOST=127.0.0.1\nPORT=4400\nWEB_PORT=5180\nPASEO_URL=http://127.0.0.1:6868\n",
      );
      const resolved = buildLaunchEnv(
        tmp,
        parseLaunchArgs(["--port", "4500", "--web-port", "5190"]),
        { PORT: "4399" },
      );
      expect(resolved.hasEnvFile).toBe(true);
      expect(resolved.serverPort).toBe(4500);
      expect(resolved.webPort).toBe(5190);
      expect(resolved.env.PASEO_URL).toBe("http://127.0.0.1:6868");
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe("needsWebBuild", () => {
  test("detects missing, fresh, and stale dist builds", () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "hs-launch-build-"));
    try {
      const webSrc = path.join(tmp, "apps/web/src");
      const sharedSrc = path.join(tmp, "packages/shared/src");
      const distDir = path.join(tmp, "apps/web/dist");
      fs.mkdirSync(webSrc, { recursive: true });
      fs.mkdirSync(sharedSrc, { recursive: true });

      const appFile = path.join(webSrc, "App.tsx");
      const sharedFile = path.join(sharedSrc, "index.ts");
      fs.writeFileSync(appFile, "export const x = 1;\n");
      fs.writeFileSync(sharedFile, "export const y = 2;\n");

      expect(needsWebBuild(tmp, { rebuild: false, noBuild: false })).toBe(true);
      expect(() => needsWebBuild(tmp, { rebuild: false, noBuild: true })).toThrow(
        /Web bundle not found/,
      );

      fs.mkdirSync(distDir, { recursive: true });
      const distIndex = path.join(distDir, "index.html");
      fs.writeFileSync(distIndex, "<html></html>\n");
      const futureTime = new Date(Date.now() + 10_000);
      fs.utimesSync(distIndex, futureTime, futureTime);

      expect(needsWebBuild(tmp, { rebuild: false, noBuild: false })).toBe(false);
      expect(needsWebBuild(tmp, { rebuild: true, noBuild: false })).toBe(true);
      expect(needsWebBuild(tmp, { rebuild: false, noBuild: true })).toBe(false);

      const newerTime = new Date(Date.now() + 20_000);
      fs.utimesSync(sharedFile, newerTime, newerTime);
      expect(needsWebBuild(tmp, { rebuild: false, noBuild: false })).toBe(true);
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe("launch CLI integration", () => {
  test("prints help and rejects invalid arguments", async () => {
    const helpProc = Bun.spawn([process.execPath, LAUNCH_SCRIPT, "--help"], {
      stdout: "pipe",
      stderr: "pipe",
    });
    const helpOut = await new Response(helpProc.stdout).text();
    expect(await helpProc.exited).toBe(0);
    expect(helpOut).toContain("bun start");
    expect(helpOut).toContain("bun run dev");

    const badProc = Bun.spawn([process.execPath, LAUNCH_SCRIPT, "--not-a-flag"], {
      stdout: "pipe",
      stderr: "pipe",
    });
    const badErr = await new Response(badProc.stderr).text();
    expect(await badProc.exited).toBe(2);
    expect(badErr).toContain("Unknown option");
  });

  test("unified launch serves web client + API on one port and stops cleanly on SIGTERM", async () => {
    const port = await getFreePort();
    const deadPaseoPort = await getFreePort();
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "hs-launch-unified-"));

    const proc = Bun.spawn([process.execPath, LAUNCH_SCRIPT, "--port", String(port)], {
      cwd: WORKSPACE_ROOT,
      env: {
        ...process.env,
        DB_PATH: path.join(tmp, "test.db"),
        PASEO_URL: `http://127.0.0.1:${deadPaseoPort}`,
      },
      stdout: "pipe",
      stderr: "pipe",
    });

    const collected = { text: "" };
    const reader = proc.stdout.getReader();

    try {
      const ready = await waitForOutput(reader, /Hypersession ready \(unified:/, collected);
      expect(ready).toBe(true);

      const healthRes = await fetch(`http://127.0.0.1:${port}/api/health`);
      expect(healthRes.status).toBe(200);
      const health = (await healthRes.json()) as { ok: boolean };
      expect(health.ok).toBe(true);

      const indexRes = await fetch(`http://127.0.0.1:${port}/`);
      expect(indexRes.status).toBe(200);
      const html = await indexRes.text();
      expect(html).toContain("<div id=\"root\">");

      const unknownApiRes = await fetch(`http://127.0.0.1:${port}/api/does-not-exist`);
      expect(unknownApiRes.status).toBe(404);

      proc.kill("SIGTERM");
      expect(await proc.exited).toBe(0);
    } finally {
      reader.releaseLock();
      try {
        proc.kill("SIGKILL");
      } catch {
        // Already exited.
      }
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }, 30_000);

  test("dev launch starts server + Vite proxy and stops both on SIGTERM", async () => {
    const serverPort = await getFreePort();
    const webPort = await getFreePort();
    const deadPaseoPort = await getFreePort();
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "hs-launch-dev-"));

    const proc = Bun.spawn(
      [
        process.execPath,
        LAUNCH_SCRIPT,
        "--dev",
        "--port",
        String(serverPort),
        "--web-port",
        String(webPort),
      ],
      {
        cwd: WORKSPACE_ROOT,
        env: {
          ...process.env,
          DB_PATH: path.join(tmp, "test.db"),
          PASEO_URL: `http://127.0.0.1:${deadPaseoPort}`,
        },
        stdout: "pipe",
        stderr: "pipe",
      },
    );

    const collected = { text: "" };
    const reader = proc.stdout.getReader();

    try {
      const ready = await waitForOutput(reader, /Hypersession ready \(dev:/, collected);
      expect(ready).toBe(true);

      const proxiedHealth = await fetch(`http://127.0.0.1:${webPort}/api/health`);
      expect(proxiedHealth.status).toBe(200);
      const health = (await proxiedHealth.json()) as { ok: boolean };
      expect(health.ok).toBe(true);

      const webRoot = await fetch(`http://127.0.0.1:${webPort}/`);
      expect(webRoot.status).toBe(200);
      const html = await webRoot.text();
      expect(html).toContain("<div id=\"root\">");

      proc.kill("SIGTERM");
      expect(await proc.exited).toBe(0);
    } finally {
      reader.releaseLock();
      try {
        proc.kill("SIGKILL");
      } catch {
        // Already exited.
      }
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }, 30_000);

  test("fails fast when the server port is already occupied", async () => {
    const blocker = net.createServer();
    const listening = Promise.withResolvers<void>();
    blocker.listen(0, "127.0.0.1", () => listening.resolve());
    await listening.promise;
    const address = blocker.address();
    if (!address || typeof address === "string") {
      blocker.close();
      throw new Error("Expected numeric port");
    }
    const busyPort = address.port;
    const deadPaseoPort = await getFreePort();
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "hs-launch-busy-"));

    try {
      const startedAt = Date.now();
      const proc = Bun.spawn(
        [process.execPath, LAUNCH_SCRIPT, "--no-build", "--port", String(busyPort)],
        {
          cwd: WORKSPACE_ROOT,
          env: {
            ...process.env,
            DB_PATH: path.join(tmp, "test.db"),
            PASEO_URL: `http://127.0.0.1:${deadPaseoPort}`,
          },
          stdout: "pipe",
          stderr: "pipe",
        },
      );
      const code = await proc.exited;
      const elapsedMs = Date.now() - startedAt;
      expect(code).not.toBe(0);
      expect(elapsedMs).toBeLessThan(10_000);
    } finally {
      blocker.close();
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  }, 15_000);
});
