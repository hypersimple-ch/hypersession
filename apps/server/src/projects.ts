import fs from "node:fs";
import path from "node:path";
import type { ConfiguredProject } from "@hypersession/shared";

function isGitRepo(dirPath: string): boolean {
  try {
    return fs.existsSync(path.join(dirPath, ".git"));
  } catch {
    return false;
  }
}

export function discoverProjects(roots: string[], maxDepth = 2): ConfiguredProject[] {
  const seen = new Set<string>();
  const results: ConfiguredProject[] = [];

  function walk(dir: string, depth: number): void {
    const resolved = path.resolve(dir);
    if (seen.has(resolved)) return;
    let stat: fs.Stats;
    try {
      stat = fs.statSync(resolved);
    } catch {
      return;
    }
    if (!stat.isDirectory()) return;

    if (isGitRepo(resolved)) {
      seen.add(resolved);
      results.push({
        name: path.basename(resolved),
        path: resolved,
        isGitRepo: true,
      });
      return;
    }

    if (depth >= maxDepth) return;
    let entries: fs.Dirent[];
    try {
      entries = fs.readdirSync(resolved, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      if (!entry.isDirectory()) continue;
      if (entry.name.startsWith(".") || entry.name === "node_modules") continue;
      walk(path.join(resolved, entry.name), depth + 1);
    }
  }

  for (const root of roots) {
    walk(root, 0);
  }

  return results.sort((a, b) => a.name.localeCompare(b.name));
}

export function resolveProject(
  query: string,
  projects: ConfiguredProject[],
): ConfiguredProject | null {
  const trimmed = query.trim();
  if (!trimmed) return null;

  // Allow explicit absolute path if it exists on disk.
  if (path.isAbsolute(trimmed) && fs.existsSync(trimmed)) {
    const resolved = path.resolve(trimmed);
    const existing = projects.find((p) => p.path === resolved);
    if (existing) return existing;
    return {
      name: path.basename(resolved),
      path: resolved,
      isGitRepo: isGitRepo(resolved),
    };
  }

  const lower = trimmed.toLowerCase();
  return (
    projects.find((p) => p.name.toLowerCase() === lower) ??
    projects.find((p) => p.name.toLowerCase().startsWith(lower)) ??
    projects.find((p) => p.name.toLowerCase().includes(lower)) ??
    projects.find((p) => p.path.toLowerCase().includes(lower)) ??
    null
  );
}
