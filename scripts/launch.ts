#!/usr/bin/env bun
import fs from "node:fs";
import path from "node:path";
import type { Subprocess } from "bun";
import type { PaseoConnectionStatus, VoiceProviderStatus } from "../packages/shared/src/index.ts";
import { loadConfig } from "../apps/server/src/config.ts";

export interface LaunchOptions {
  dev: boolean;
  open: boolean;
  rebuild: boolean;
  noBuild: boolean;
  help: boolean;
  host?: string;
  port?: number;
  webHost?: string;
  webPort?: number;
}

interface HealthResponse {
  ok: boolean;
  paseo?: PaseoConnectionStatus;
  voice?: VoiceProviderStatus;
}

export const LAUNCH_HELP = `Usage:
  bun start [-- <options>]          Launch Hypersession (unified server + built web client)
  bun run dev [-- <options>]        Launch Hypersession in dev mode (server --watch + Vite HMR)
  ./scripts/launch.ts [<options>]   Run the launcher directly

Options:
  --dev                 Run server with --watch and web client with Vite HMR
  --open                Open the web client URL in the default browser once ready
  --host <host>         Override server HOST (default: from .env or 127.0.0.1)
  --port <port>         Override server PORT (default: from .env or 4310)
  --web-host <host>     Override Vite WEB_HOST in --dev mode (default: from .env or 127.0.0.1)
  --web-port <port>     Override Vite WEB_PORT in --dev mode (default: from .env or 5173)
  --rebuild             Force rebuilding apps/web before starting (unified mode)
  --no-build            Skip building apps/web in unified mode (requires existing apps/web/dist)
  -h, --help            Show this help message
`;

function parsePortValue(flag: string, raw: string | undefined): number {
  if (!raw || !/^\d+$/.test(raw)) {
    throw new Error(`Invalid value for ${flag}: expected an integer port between 1 and 65535.`);
  }
  const value = Number(raw);
  if (!Number.isInteger(value) || value < 1 || value > 65535) {
    throw new Error(`Invalid value for ${flag}: expected an integer port between 1 and 65535.`);
  }
  return value;
}

function requireOptionValue(flag: string, raw: string | undefined): string {
  const value = raw?.trim();
  if (!value) {
    throw new Error(`Missing value for ${flag}.`);
  }
  return value;
}

export function parseLaunchArgs(argv: string[]): LaunchOptions {
  const options: LaunchOptions = {
    dev: false,
    open: false,
    rebuild: false,
    noBuild: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const token = argv[i]!;
    if (token === "--") continue;

    let flag = token;
    let inlineValue: string | undefined;
    const eqIndex = token.indexOf("=");
    if (token.startsWith("--") && eqIndex > 2) {
      flag = token.slice(0, eqIndex);
      inlineValue = token.slice(eqIndex + 1);
    }

    const consumeValue = (): string | undefined => {
      if (inlineValue !== undefined) return inlineValue;
      const next = argv[i + 1];
      if (next === undefined || next.startsWith("-")) return undefined;
      i++;
      return next;
    };

    switch (flag) {
      case "--dev":
        if (inlineValue !== undefined) throw new Error(`Flag ${flag} does not accept a value.`);
        options.dev = true;
        break;
      case "--open":
        if (inlineValue !== undefined) throw new Error(`Flag ${flag} does not accept a value.`);
        options.open = true;
        break;
      case "--rebuild":
        if (inlineValue !== undefined) throw new Error(`Flag ${flag} does not accept a value.`);
        options.rebuild = true;
        break;
      case "--no-build":
        if (inlineValue !== undefined) throw new Error(`Flag ${flag} does not accept a value.`);
        options.noBuild = true;
        break;
      case "-h":
      case "--help":
        if (inlineValue !== undefined) throw new Error(`Flag ${flag} does not accept a value.`);
        options.help = true;
        break;
      case "--host":
        options.host = requireOptionValue(flag, consumeValue());
        break;
      case "--port":
        options.port = parsePortValue(flag, consumeValue());
        break;
      case "--web-host":
        options.webHost = requireOptionValue(flag, consumeValue());
        break;
      case "--web-port":
        options.webPort = parsePortValue(flag, consumeValue());
        break;
      default:
        throw new Error(`Unknown option: ${token}. Run with --help for usage.`);
    }
  }

  if (options.rebuild && options.noBuild) {
    throw new Error("Options --rebuild and --no-build cannot be used together.");
  }

  return options;
}

export function resolveWorkspaceRoot(scriptPath: string = import.meta.path): string {
  const realScriptPath = fs.realpathSync(scriptPath);
  return path.resolve(path.dirname(realScriptPath), "..");
}

export function loadEnvFile(filePath: string, targetEnv: NodeJS.ProcessEnv): boolean {
  if (!fs.existsSync(filePath)) return false;
  const content = fs.readFileSync(filePath, "utf8");
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const eq = line.indexOf("=");
    if (eq <= 0) continue;
    const key = line.slice(0, eq).trim();
    if (!key || targetEnv[key] !== undefined) continue;
    let value = line.slice(eq + 1).trim();
    if (
      (value.startsWith('"') && value.endsWith('"')) ||
      (value.startsWith("'") && value.endsWith("'"))
    ) {
      value = value.slice(1, -1);
    }
    targetEnv[key] = value;
  }
  return true;
}

export function resolveConnectHost(host: string): string {
  const trimmed = host.trim();
  if (!trimmed || trimmed === "0.0.0.0") return "127.0.0.1";
  if (trimmed === "::" || trimmed === "[::]") return "::1";
  return trimmed.replace(/^\[|\]$/g, "");
}

export function formatUrlHost(host: string): string {
  const bare = host.trim().replace(/^\[|\]$/g, "");
  return bare.includes(":") ? `[${bare}]` : bare;
}

export function formatHttpUrl(host: string, port: number, pathname = ""): string {
  return `http://${formatUrlHost(resolveConnectHost(host))}:${port}${pathname}`;
}

export function resolveViteBin(workspaceRoot: string): string | null {
  const candidates = [
    path.join(workspaceRoot, "apps/web/node_modules/vite/bin/vite.js"),
    path.join(workspaceRoot, "node_modules/vite/bin/vite.js"),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

export function checkDependenciesInstalled(workspaceRoot: string): string | null {
  const viteBin = resolveViteBin(workspaceRoot);
  const serverDeps = [
    path.join(workspaceRoot, "apps/server/node_modules/@getpaseo/client"),
    path.join(workspaceRoot, "node_modules/@getpaseo/client"),
  ];
  const hasServerDeps = serverDeps.some((candidate) => fs.existsSync(candidate));
  if (!viteBin || !hasServerDeps) {
    return 'Dependencies are not installed. Run "bun install" from the repository root first.';
  }
  return null;
}

function hasNewerFile(targetPath: string, thresholdMtimeMs: number): boolean {
  if (!fs.existsSync(targetPath)) return false;
  const stat = fs.statSync(targetPath);
  if (stat.isFile()) {
    return stat.mtimeMs > thresholdMtimeMs;
  }
  if (!stat.isDirectory()) return false;
  for (const entry of fs.readdirSync(targetPath, { withFileTypes: true })) {
    if (entry.name === "node_modules" || entry.name === "dist") continue;
    const childPath = path.join(targetPath, entry.name);
    if (hasNewerFile(childPath, thresholdMtimeMs)) {
      return true;
    }
  }
  return false;
}

export function needsWebBuild(
  workspaceRoot: string,
  opts: { rebuild: boolean; noBuild: boolean },
): boolean {
  const distIndex = path.join(workspaceRoot, "apps/web/dist/index.html");
  const distExists = fs.existsSync(distIndex);

  if (opts.noBuild) {
    if (!distExists) {
      throw new Error(
        `Web bundle not found at ${path.relative(workspaceRoot, distIndex)}. Run "bun run build" or omit --no-build.`,
      );
    }
    return false;
  }

  if (opts.rebuild || !distExists) {
    return true;
  }

  const distMtimeMs = fs.statSync(distIndex).mtimeMs;
  const watchedInputs = [
    path.join(workspaceRoot, "apps/web/src"),
    path.join(workspaceRoot, "apps/web/index.html"),
    path.join(workspaceRoot, "apps/web/package.json"),
    path.join(workspaceRoot, "apps/web/vite.config.ts"),
    path.join(workspaceRoot, "packages/shared/src"),
    path.join(workspaceRoot, "packages/shared/package.json"),
  ];

  for (const inputPath of watchedInputs) {
    if (hasNewerFile(inputPath, distMtimeMs)) {
      return true;
    }
  }
  return false;
}

export function buildLaunchEnv(
  workspaceRoot: string,
  options: LaunchOptions,
  baseEnv: NodeJS.ProcessEnv = process.env,
): {
  env: NodeJS.ProcessEnv;
  hasEnvFile: boolean;
  serverHost: string;
  serverPort: number;
  webHost: string;
  webPort: number;
} {
  const env: NodeJS.ProcessEnv = { ...baseEnv };
  const hasEnvFile = loadEnvFile(path.join(workspaceRoot, ".env"), env);

  if (options.host !== undefined) env.HOST = options.host;
  if (options.port !== undefined) env.PORT = String(options.port);
  if (options.webHost !== undefined) env.WEB_HOST = options.webHost;
  if (options.webPort !== undefined) env.WEB_PORT = String(options.webPort);

  const serverConfig = loadConfig(env);
  env.HOST = serverConfig.host;
  env.PORT = String(serverConfig.port);

  const webHost = env.WEB_HOST?.trim() || "127.0.0.1";
  const parsedWebPort = Number(env.WEB_PORT ?? "5173");
  const webPort =
    Number.isInteger(parsedWebPort) && parsedWebPort >= 1 && parsedWebPort <= 65535
      ? parsedWebPort
      : 5173;
  env.WEB_HOST = webHost;
  env.WEB_PORT = String(webPort);

  return {
    env,
    hasEnvFile,
    serverHost: serverConfig.host,
    serverPort: serverConfig.port,
    webHost,
    webPort,
  };
}

function pipePrefixed(
  stream: ReadableStream<Uint8Array> | null | undefined,
  prefix: string,
  write: (chunk: string) => void,
): void {
  if (!stream) return;
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffered = "";

  void (async () => {
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffered += decoder.decode(value, { stream: true });
        let newlineIndex = buffered.indexOf("\n");
        while (newlineIndex !== -1) {
          const line = buffered.slice(0, newlineIndex + 1);
          buffered = buffered.slice(newlineIndex + 1);
          write(`${prefix} ${line}`);
          newlineIndex = buffered.indexOf("\n");
        }
      }
      buffered += decoder.decode();
      if (buffered.length > 0) {
        write(`${prefix} ${buffered}\n`);
      }
    } catch {
      // Stream closed during teardown.
    }
  })();
}

async function waitForHttpReady<T>(
  url: string,
  options: {
    timeoutMs: number;
    intervalMs: number;
    isAborted: () => boolean;
    parse?: (res: Response) => Promise<T | null>;
  },
): Promise<T | true> {
  const deadline = Date.now() + options.timeoutMs;
  let lastError = "connection refused";

  while (Date.now() < deadline) {
    if (options.isAborted()) {
      throw new Error(`Process exited before ${url} became ready.`);
    }
    try {
      const response = await fetch(url, { signal: AbortSignal.timeout(1_500) });
      if (options.parse) {
        const parsed = await options.parse(response);
        if (parsed !== null) return parsed;
        lastError = `HTTP ${response.status}`;
      } else if (response.status < 500) {
        return true;
      } else {
        lastError = `HTTP ${response.status}`;
      }
    } catch (err) {
      lastError = err instanceof Error ? err.message : String(err);
    }

    const remaining = deadline - Date.now();
    if (remaining <= 0 || options.isAborted()) break;
    await Bun.sleep(Math.min(options.intervalMs, remaining));
  }

  if (options.isAborted()) {
    throw new Error(`Process exited before ${url} became ready.`);
  }
  throw new Error(`Timed out waiting for ${url} (${lastError}).`);
}

function openBrowser(url: string): void {
  const cmd =
    process.platform === "darwin"
      ? ["open", url]
      : process.platform === "win32"
        ? ["cmd", "/c", "start", "", url]
        : ["xdg-open", url];

  try {
    const child = Bun.spawn(cmd, {
      stdin: "ignore",
      stdout: "ignore",
      stderr: "ignore",
    });
    child.unref();
  } catch (err) {
    console.warn(
      `[launch] Could not open browser automatically (${err instanceof Error ? err.message : String(err)}). Open ${url} manually.`,
    );
  }
}

async function stopChildren(
  children: Array<{ name: string; proc: Subprocess }>,
  force = false,
): Promise<void> {
  if (children.length === 0) return;

  for (const child of children) {
    try {
      child.proc.kill(force ? "SIGKILL" : "SIGTERM");
    } catch {
      // Child already exited.
    }
  }

  if (force) return;

  const allExited = Promise.all(children.map((child) => child.proc.exited.catch(() => 0)));
  const timedOut = await Promise.race([
    allExited.then(() => false),
    Bun.sleep(5_000).then(() => true),
  ]);

  if (timedOut) {
    for (const child of children) {
      try {
        child.proc.kill("SIGKILL");
      } catch {
        // Ignore already-exited children.
      }
    }
    await allExited;
  }
}

function printReadyBanner(params: {
  mode: "unified" | "dev";
  webUrl: string;
  serverUrl: string;
  serverHost: string;
  serverPort: number;
  webHost: string;
  webPort: number;
  health: HealthResponse;
  hasEnvFile: boolean;
}): void {
  const lines: string[] = [
    "",
    `Hypersession ready (${params.mode === "dev" ? "dev: server watch + Vite HMR" : "unified: server + web client"})`,
    `  Web UI:     ${params.webUrl}${
      params.mode === "dev" && params.webHost === "0.0.0.0"
        ? ` (listening on 0.0.0.0:${params.webPort})`
        : params.mode === "unified" && params.serverHost === "0.0.0.0"
          ? ` (listening on 0.0.0.0:${params.serverPort})`
          : ""
    }`,
  ];

  if (params.mode === "dev") {
    lines.push(
      `  Server API: ${params.serverUrl}${
        params.serverHost === "0.0.0.0" ? ` (listening on 0.0.0.0:${params.serverPort})` : ""
      }`,
    );
  }

  const paseo = params.health.paseo;
  if (paseo) {
    lines.push(
      paseo.connected
        ? `  Paseo:      connected (${paseo.url}${paseo.serverId ? `, server=${paseo.serverId}` : ""})`
        : `  Paseo:      disconnected (${paseo.url}) — start Paseo daemon; auto-reconnects every 5s`,
    );
  }

  const voice = params.health.voice;
  if (voice) {
    const configured: string[] = [];
    if (voice.elevenlabs.configured) configured.push("elevenlabs");
    if (voice.openai.configured) configured.push("openai");
    lines.push(
      configured.length > 0
        ? `  Voice:      ${voice.defaultProvider} (configured: ${configured.join(", ")})`
        : "  Voice:      no API key configured — set ELEVENLABS_API_KEY or OPENAI_API_KEY in .env",
    );
  }

  if (!params.hasEnvFile) {
    lines.push("  Note:       no .env file found — copy .env.example to .env to configure keys");
  }

  lines.push("  Press Ctrl+C to stop.", "");
  console.log(lines.join("\n"));
}

async function runLauncher(argv: string[]): Promise<number> {
  let options: LaunchOptions;
  try {
    options = parseLaunchArgs(argv);
  } catch (err) {
    console.error(`[launch] ${err instanceof Error ? err.message : String(err)}`);
    return 2;
  }

  if (options.help) {
    console.log(LAUNCH_HELP.trimEnd());
    return 0;
  }

  const workspaceRoot = resolveWorkspaceRoot();
  const depError = checkDependenciesInstalled(workspaceRoot);
  if (depError) {
    console.error(`[launch] ${depError}`);
    return 1;
  }

  const viteBin = resolveViteBin(workspaceRoot)!;
  const { env, hasEnvFile, serverHost, serverPort, webHost, webPort } = buildLaunchEnv(
    workspaceRoot,
    options,
  );

  if (!options.dev) {
    let shouldBuild: boolean;
    try {
      shouldBuild = needsWebBuild(workspaceRoot, {
        rebuild: options.rebuild,
        noBuild: options.noBuild,
      });
    } catch (err) {
      console.error(`[launch] ${err instanceof Error ? err.message : String(err)}`);
      return 1;
    }

    if (shouldBuild) {
      console.log("[launch] Building web client (@hypersession/web)...");
      const buildProc = Bun.spawn([process.execPath, viteBin, "build"], {
        cwd: path.join(workspaceRoot, "apps/web"),
        env,
        stdin: "ignore",
        stdout: "inherit",
        stderr: "inherit",
      });
      const buildCode = await buildProc.exited;
      if (buildCode !== 0) {
        console.error(`[launch] Web client build failed (exit ${buildCode}).`);
        return buildCode;
      }
    }
  }

  const children: Array<{ name: string; proc: Subprocess }> = [];
  let shuttingDown = false;
  let forceKilling = false;
  let serverExited = false;
  let webExited = false;

  const initiateShutdown = async (exitCode: number): Promise<never> => {
    if (shuttingDown) {
      if (!forceKilling) {
        forceKilling = true;
        await stopChildren(children, true);
      }
      process.exit(exitCode);
    }
    shuttingDown = true;
    await stopChildren(children, false);
    process.exit(exitCode);
  };

  process.on("SIGINT", () => {
    void initiateShutdown(0);
  });
  process.on("SIGTERM", () => {
    void initiateShutdown(0);
  });

  const serverArgs = options.dev
    ? [process.execPath, "--watch", "src/index.ts"]
    : [process.execPath, "src/index.ts"];

  const serverProc = Bun.spawn(serverArgs, {
    cwd: path.join(workspaceRoot, "apps/server"),
    env,
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  children.push({ name: "server", proc: serverProc });
  pipePrefixed(serverProc.stdout, "[server]", (chunk) => process.stdout.write(chunk));
  pipePrefixed(serverProc.stderr, "[server]", (chunk) => process.stderr.write(chunk));

  const serverExitPromise = serverProc.exited.then((code) => {
    serverExited = true;
    return code;
  });

  const serverUrl = formatHttpUrl(serverHost, serverPort);
  const healthUrl = formatHttpUrl(serverHost, serverPort, "/api/health");

  let health: HealthResponse;
  try {
    health = (await waitForHttpReady<HealthResponse>(healthUrl, {
      timeoutMs: 20_000,
      intervalMs: 150,
      isAborted: () => shuttingDown || serverExited,
      parse: async (res) => {
        if (!res.ok) return null;
        const json = (await res.json()) as HealthResponse;
        return json.ok ? json : null;
      },
    })) as HealthResponse;
  } catch (err) {
    if (!shuttingDown) {
      console.error(`[launch] Server failed to start: ${err instanceof Error ? err.message : String(err)}`);
    }
    shuttingDown = true;
    await stopChildren(children, false);
    const code = serverExited ? await serverExitPromise : 1;
    return code === 0 ? 1 : code;
  }

  let webUrl = serverUrl;
  let webExitPromise: Promise<number> | null = null;

  if (options.dev) {
    const webProc = Bun.spawn(
      [
        process.execPath,
        viteBin,
        "--host",
        webHost,
        "--port",
        String(webPort),
        "--strictPort",
      ],
      {
        cwd: path.join(workspaceRoot, "apps/web"),
        env,
        stdin: "ignore",
        stdout: "pipe",
        stderr: "pipe",
      },
    );
    children.push({ name: "web", proc: webProc });
    pipePrefixed(webProc.stdout, "[web]", (chunk) => process.stdout.write(chunk));
    pipePrefixed(webProc.stderr, "[web]", (chunk) => process.stderr.write(chunk));

    webExitPromise = webProc.exited.then((code) => {
      webExited = true;
      return code;
    });

    webUrl = formatHttpUrl(webHost, webPort);
    try {
      await waitForHttpReady(webUrl, {
        timeoutMs: 20_000,
        intervalMs: 150,
        isAborted: () => shuttingDown || serverExited || webExited,
      });
    } catch (err) {
      if (!shuttingDown) {
        console.error(
          `[launch] Web client failed to start: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
      shuttingDown = true;
      await stopChildren(children, false);
      const code = webExited ? await webExitPromise : serverExited ? await serverExitPromise : 1;
      return code === 0 ? 1 : code;
    }
  }

  printReadyBanner({
    mode: options.dev ? "dev" : "unified",
    webUrl,
    serverUrl,
    serverHost,
    serverPort,
    webHost,
    webPort,
    health,
    hasEnvFile,
  });

  if (options.open) {
    openBrowser(webUrl);
  }

  if (webExitPromise) {
    const first = await Promise.race([
      serverExitPromise.then((code) => ({ name: "server", code })),
      webExitPromise.then((code) => ({ name: "web", code })),
    ]);

    if (!shuttingDown) {
      shuttingDown = true;
      console.error(`[launch] ${first.name} exited unexpectedly (code ${first.code}); stopping remaining processes.`);
      await stopChildren(children, false);
      return first.code === 0 ? 1 : first.code;
    }
    return 0;
  }

  const exitCode = await serverExitPromise;
  return shuttingDown ? 0 : exitCode;
}

if (import.meta.main) {
  const code = await runLauncher(process.argv.slice(2));
  process.exit(code);
}
