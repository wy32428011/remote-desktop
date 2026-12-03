#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const SEMVER_RE = /^(\d+)\.(\d+)\.(\d+)$/;
const TAG_SEMVER_RE = /^v(\d+)\.(\d+)\.(\d+)$/;

function runGit(args, options = {}) {
  return execFileSync("git", args, {
    encoding: "utf-8",
    stdio: ["ignore", "pipe", "pipe"],
    ...options,
  }).trimEnd();
}

function runGh(args, options = {}) {
  return execFileSync("gh", args, {
    encoding: "utf-8",
    stdio: ["ignore", "pipe", "pipe"],
    ...options,
  }).trimEnd();
}

function runGhJson(args) {
  const out = runGh(args);
  return out ? JSON.parse(out) : null;
}

function sleepMs(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function findPrevSemverTag(version) {
  const tags = listSemverTags();
  for (const item of tags) {
    if (compareSemver(item.version, version) < 0) {
      return item.tag;
    }
  }
  return "";
}

function formatExecError(err) {
  if (!err || typeof err !== "object") {
    return String(err);
  }
  const stderr = typeof err.stderr === "string" ? err.stderr.trim() : "";
  const stdout = typeof err.stdout === "string" ? err.stdout.trim() : "";
  const msg = err.message || String(err);
  return [msg, stderr, stdout].filter(Boolean).join("\n");
}

function parseSemver(ver) {
  const m = SEMVER_RE.exec(String(ver).trim());
  if (!m) {
    throw new Error(`Invalid semver "${ver}". Expected X.Y.Z format.`);
  }
  return [Number(m[1]), Number(m[2]), Number(m[3])];
}

function compareSemver(a, b) {
  const pa = parseSemver(a);
  const pb = parseSemver(b);
  for (let i = 0; i < 3; i += 1) {
    if (pa[i] !== pb[i]) {
      return pa[i] - pb[i];
    }
  }
  return 0;
}

function bumpSemver(ver, level) {
  const [major, minor, patch] = parseSemver(ver);
  switch (level) {
    case "major":
      return `${major + 1}.0.0`;
    case "minor":
      return `${major}.${minor + 1}.0`;
    case "patch":
      return `${major}.${minor}.${patch + 1}`;
    case "current":
      return `${major}.${minor}.${patch}`;
    default:
      throw new Error(`Unsupported bump level "${level}".`);
  }
}

function readWorkspaceCargoVersion(cargoTomlPath = "Cargo.toml") {
  const raw = fs.readFileSync(cargoTomlPath, "utf-8");
  const lines = raw.split(/\r?\n/);
  let inWorkspacePkg = false;
  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
      inWorkspacePkg = trimmed === "[workspace.package]";
      continue;
    }
    if (inWorkspacePkg) {
      const m = /^\s*version\s*=\s*"([^"]+)"/.exec(line);
      if (m) {
        parseSemver(m[1]);
        return m[1];
      }
    }
  }
  throw new Error("Could not find [workspace.package] version in Cargo.toml.");
}

function writeWorkspaceCargoVersion(version, cargoTomlPath = "Cargo.toml") {
  const raw = fs.readFileSync(cargoTomlPath, "utf-8");
  const eol = raw.includes("\r\n") ? "\r\n" : "\n";
  const lines = raw.split(/\r?\n/);
  let inWorkspacePkg = false;
  let updated = false;

  const nextLines = lines.map((line) => {
    const trimmed = line.trim();
    if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
      inWorkspacePkg = trimmed === "[workspace.package]";
      return line;
    }
    if (inWorkspacePkg && !updated) {
      const m = /^(\s*version\s*=\s*")([^"]+)(".*)$/.exec(line);
      if (m) {
        updated = true;
        return `${m[1]}${version}${m[3]}`;
      }
    }
    return line;
  });

  if (!updated) {
    throw new Error("Failed to update [workspace.package] version in Cargo.toml.");
  }
  fs.writeFileSync(cargoTomlPath, nextLines.join(eol), "utf-8");
}

function writeJsonVersion(filePath, version) {
  const raw = fs.readFileSync(filePath, "utf-8");
  const eol = raw.includes("\r\n") ? "\r\n" : "\n";
  const data = JSON.parse(raw);
  data.version = version;
  const serialized = `${JSON.stringify(data, null, 2)}\n`.replace(/\n/g, eol);
  fs.writeFileSync(filePath, serialized, "utf-8");
}

function readJsonVersion(filePath) {
  const data = JSON.parse(fs.readFileSync(filePath, "utf-8"));
  return data.version;
}

function readCargoLockPackageVersion(packageName, lockPath = "Cargo.lock") {
  const raw = fs.readFileSync(lockPath, "utf-8").replace(/\r\n/g, "\n");
  const blocks = raw.split(/\n\[\[package\]\]\n/);
  for (const block of blocks) {
    if (new RegExp(`^name\\s*=\\s*"${packageName}"$`, "m").test(block)) {
      const m = /^version\s*=\s*"([^"]+)"$/m.exec(block);
      if (m) {
        return m[1];
      }
    }
  }
  return null;
}

function listSemverTags() {
  const out = runGit(["tag", "--list", "v*"]);
  if (!out) {
    return [];
  }
  const versions = [];
  for (const line of out.split(/\r?\n/)) {
    const tag = line.trim();
    const m = TAG_SEMVER_RE.exec(tag);
    if (m) {
      versions.push({
        tag,
        version: `${m[1]}.${m[2]}.${m[3]}`,
      });
    }
  }
  versions.sort((a, b) => compareSemver(b.version, a.version));
  return versions;
}

function tagExists(tag) {
  try {
    execFileSync("git", ["rev-parse", "-q", "--verify", `refs/tags/${tag}`], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    return true;
  } catch {
    return false;
  }
}

function isAutomatedReleaseSubject(subject) {
  const s = subject.trim();
  return (
    /^chore\(release\):/i.test(s) ||
    s.includes("[skip ci]") ||
    s.includes("[no-release]")
  );
}

function getCommits(prevTag) {
  const range = prevTag ? `${prevTag}..HEAD` : "HEAD";
  let out = "";
  try {
    out = runGit([
      "log",
      range,
      "--no-merges",
      "--date=short",
      "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ad",
    ]);
  } catch {
    return [];
  }
  if (!out) {
    return [];
  }
  const commits = [];
  for (const line of out.split(/\r?\n/)) {
    if (!line.trim()) {
      continue;
    }
    const [hash, shortHash, subject, author, date] = line.split("\x1f");
    if (!subject || isAutomatedReleaseSubject(subject)) {
      continue;
    }
    commits.push({ hash, shortHash, subject, author, date });
  }
  return commits;
}

function setOutputs(map) {
  const githubOutput = process.env.GITHUB_OUTPUT;
  const lines = Object.entries(map).map(([k, v]) => `${k}=${v}`);
  if (githubOutput) {
    fs.appendFileSync(githubOutput, `${lines.join("\n")}\n`, "utf-8");
  }
  for (const line of lines) {
    console.log(line);
  }
}

function isWorkspaceVersionSynced(version) {
  try {
    const cargoVer = readWorkspaceCargoVersion("Cargo.toml");
    const pkgVer = readJsonVersion(path.join("apps", "desktop", "package.json"));
    const tauriVer = readJsonVersion(path.join("apps", "desktop", "src-tauri", "tauri.conf.json"));
    const lockVer = readCargoLockPackageVersion("rd-desktop", "Cargo.lock");
    return (
      cargoVer === version &&
      pkgVer === version &&
      tauriVer === version &&
      lockVer === version
    );
  } catch {
    return false;
  }
}

function cmdPlan() {
  const eventName = (process.env.EVENT_NAME || "push").trim();
  const bumpType = (process.env.BUMP_TYPE || "patch").trim() || "patch";
  const customVersion = (process.env.CUSTOM_VERSION || "").trim();

  const manifestVer = readWorkspaceCargoVersion("Cargo.toml");
  const tags = listSemverTags();
  const prevTag = tags.length > 0 ? tags[0].tag : "";
  const prevVer = tags.length > 0 ? tags[0].version : "";
  const builtSha = runGit(["rev-parse", "HEAD"]);

  let nextVersion;

  if (customVersion) {
    parseSemver(customVersion);
    nextVersion = customVersion;
  } else if (!prevTag) {
    if (eventName === "workflow_dispatch" && (bumpType === "minor" || bumpType === "major")) {
      nextVersion = bumpSemver(manifestVer, bumpType);
    } else {
      nextVersion = manifestVer;
    }
  } else if (eventName === "workflow_dispatch") {
    if (bumpType === "current") {
      nextVersion = manifestVer;
    } else {
      const base = compareSemver(manifestVer, prevVer) > 0 ? manifestVer : prevVer;
      nextVersion = bumpSemver(base, bumpType);
    }
  } else {
    const commits = getCommits(prevTag);
    if (commits.length === 0 && compareSemver(manifestVer, prevVer) <= 0) {
      console.log(`No releasable commits since ${prevTag}; skipping release.`);
      setOutputs({
        should_release: "false",
        prev_tag: prevTag,
        version: prevVer,
        tag: prevTag,
        built_sha: builtSha,
      });
      return;
    }
    if (compareSemver(manifestVer, prevVer) > 0) {
      nextVersion = manifestVer;
    } else {
      nextVersion = bumpSemver(prevVer, "patch");
    }
  }

  const nextTag = `v${nextVersion}`;
  if (tagExists(nextTag)) {
    throw new Error(`Tag ${nextTag} already exists. Refusing to overwrite existing release tag.`);
  }

  setOutputs({
    should_release: "true",
    prev_tag: prevTag,
    version: nextVersion,
    tag: nextTag,
    built_sha: builtSha,
    needs_bump: isWorkspaceVersionSynced(nextVersion) ? "false" : "true",
  });
}

const BOOLEAN_FLAGS = new Set(["skip-changelog"]);

function parseCliArgs(args) {
  const result = {};
  for (let i = 0; i < args.length; i += 1) {
    const token = args[i];
    if (!token.startsWith("--")) {
      continue;
    }
    const key = token.slice(2);
    if (BOOLEAN_FLAGS.has(key)) {
      const next = i + 1 < args.length ? args[i + 1] : "";
      if (next === "true" || next === "false") {
        result[key] = next;
        i += 1;
      } else {
        result[key] = "true";
      }
      continue;
    }
    const val = i + 1 < args.length ? args[i + 1] : "";
    if (val.startsWith("--")) {
      result[key] = "";
    } else {
      result[key] = val;
      i += 1;
    }
  }
  return result;
}

function cmdBump(args) {
  const opts = parseCliArgs(args);
  const version = (opts.version || "").trim();
  parseSemver(version);

  const cargoPath = "Cargo.toml";
  const pkgPath = path.join("apps", "desktop", "package.json");
  const tauriConfPath = path.join("apps", "desktop", "src-tauri", "tauri.conf.json");

  writeWorkspaceCargoVersion(version, cargoPath);
  writeJsonVersion(pkgPath, version);
  writeJsonVersion(tauriConfPath, version);

  execFileSync("cargo", ["update", "--workspace"], { stdio: "inherit" });

  const checks = [
    ["Cargo.toml", readWorkspaceCargoVersion(cargoPath)],
    [pkgPath, readJsonVersion(pkgPath)],
    [tauriConfPath, readJsonVersion(tauriConfPath)],
    ["Cargo.lock (rd-desktop)", readCargoLockPackageVersion("rd-desktop", "Cargo.lock")],
  ];

  for (const [label, actual] of checks) {
    if (actual !== version) {
      throw new Error(`Version verification failed for ${label}: expected ${version}, got ${actual}`);
    }
  }

  console.log(`Successfully synchronized workspace version to ${version}`);
}

function groupCommits(commits) {
  const groups = [
    { key: "feat", title: "✨ 新功能", items: [] },
    { key: "fix", title: "🐛 问题修复", items: [] },
    { key: "perf", title: "⚡ 性能优化", items: [] },
    { key: "refactor", title: "♻️ 重构与改进", items: [] },
    { key: "docs", title: "📝 文档更新", items: [] },
    { key: "chore", title: "🔧 构建与工程", items: [] },
    { key: "other", title: "📌 更新内容", items: [] },
  ];

  const byKey = new Map(groups.map((g) => [g.key, g]));
  const ccRe = /^(feat|fix|perf|refactor|docs|style|test|ci|build|chore)(?:\([^)]+\))?!?:\s*.+$/i;

  for (const c of commits) {
    const m = ccRe.exec(c.subject.trim());
    let target = "other";
    if (m) {
      const kind = m[1].toLowerCase();
      if (kind === "feat") target = "feat";
      else if (kind === "fix") target = "fix";
      else if (kind === "perf") target = "perf";
      else if (kind === "refactor" || kind === "style") target = "refactor";
      else if (kind === "docs") target = "docs";
      else target = "chore";
    }
    byKey.get(target).items.push(c);
  }

  return groups.filter((g) => g.items.length > 0);
}

function renderCommitSections(commits, repo) {
  if (commits.length === 0) {
    return "#### 📌 更新内容\n- 手动触发版本发布\n";
  }
  const groups = groupCommits(commits);
  const parts = [];
  for (const g of groups) {
    parts.push(`#### ${g.title}`);
    for (const c of g.items) {
      const link = repo
        ? `([\`${c.shortHash}\`](https://github.com/${repo}/commit/${c.hash}))`
        : `(\`${c.shortHash}\`)`;
      parts.push(`- ${c.subject} ${link} — ${c.author}`);
    }
    parts.push("");
  }
  return parts.join("\n");
}

const PLATFORM_ORDER = ["windows", "macos", "linux", "android", "ios"];
const PLATFORM_DISPLAY = {
  windows: "Windows",
  macos: "macOS",
  linux: "Linux",
  android: "Android",
  ios: "iOS",
};

const MANIFEST_INSTALLER_KINDS = new Set([
  "nsis",
  "msi",
  "dmg",
  "appimage",
  "deb",
  "rpm",
  "apk",
  "aab",
  "ipa",
]);

function detectArch(lower, defaultArch) {
  if (lower.includes("universal")) return "universal";
  if (lower.includes("aarch64") || lower.includes("arm64")) return "aarch64";
  if (lower.includes("armv7") || lower.includes("armeabi")) return "armv7";
  if (lower.includes("x86_64") || lower.includes("x64") || lower.includes("amd64")) return "x86_64";
  return defaultArch;
}

function classifyArtifact(name) {
  const lower = name.toLowerCase();
  if (lower.endsWith(".exe")) {
    const arch = detectArch(lower, "x86_64");
    return {
      platform: "windows",
      arch,
      installerKind: "nsis",
      platformKey: `windows-${arch}-nsis`,
      typeLabel: `Windows ${arch === "aarch64" ? "ARM64" : "x64"} NSIS 安装程序`,
    };
  }
  if (lower.endsWith(".msi")) {
    const arch = detectArch(lower, "x86_64");
    return {
      platform: "windows",
      arch,
      installerKind: "msi",
      platformKey: `windows-${arch}-msi`,
      typeLabel: `Windows ${arch === "aarch64" ? "ARM64" : "x64"} MSI 安装包`,
    };
  }
  if (lower.endsWith(".dmg")) {
    const arch = detectArch(lower, "universal");
    const archLabel = arch === "universal" ? "Universal" : arch === "aarch64" ? "Apple Silicon" : "Intel x64";
    return {
      platform: "macos",
      arch,
      installerKind: "dmg",
      platformKey: `macos-${arch}-dmg`,
      typeLabel: `macOS (${archLabel}) DMG 镜像`,
    };
  }
  if (lower.endsWith(".app.tar.gz")) {
    const arch = detectArch(lower, "universal");
    const archLabel = arch === "universal" ? "Universal" : arch === "aarch64" ? "Apple Silicon" : "Intel x64";
    return {
      platform: "macos",
      arch,
      installerKind: "app",
      platformKey: `macos-${arch}-app`,
      typeLabel: `macOS (${archLabel}) APP 归档`,
    };
  }
  if (lower.endsWith(".appimage")) {
    const arch = detectArch(lower, "x86_64");
    return {
      platform: "linux",
      arch,
      installerKind: "appimage",
      platformKey: `linux-${arch}-appimage`,
      typeLabel: `Linux (${arch}) AppImage`,
    };
  }
  if (lower.endsWith(".deb")) {
    const arch = detectArch(lower, "x86_64");
    return {
      platform: "linux",
      arch,
      installerKind: "deb",
      platformKey: `linux-${arch}-deb`,
      typeLabel: `Linux (${arch}) DEB 安装包`,
    };
  }
  if (lower.endsWith(".rpm")) {
    const arch = detectArch(lower, "x86_64");
    return {
      platform: "linux",
      arch,
      installerKind: "rpm",
      platformKey: `linux-${arch}-rpm`,
      typeLabel: `Linux (${arch}) RPM 安装包`,
    };
  }
  if (lower.endsWith(".apk")) {
    const arch = detectArch(lower, "universal");
    return {
      platform: "android",
      arch,
      installerKind: "apk",
      platformKey: `android-${arch}-apk`,
      typeLabel: `Android (${arch}) APK 安装包`,
    };
  }
  if (lower.endsWith(".aab")) {
    const arch = detectArch(lower, "universal");
    return {
      platform: "android",
      arch,
      installerKind: "aab",
      platformKey: `android-${arch}-aab`,
      typeLabel: `Android (${arch}) AAB 商店包`,
    };
  }
  if (lower.endsWith(".ipa")) {
    return {
      platform: "ios",
      arch: "arm64",
      installerKind: "ipa",
      platformKey: "ios-arm64-ipa",
      typeLabel: "iOS (arm64) IPA 安装包",
    };
  }
  if (lower.endsWith(".xcarchive.zip")) {
    return {
      platform: "ios",
      arch: "arm64",
      installerKind: "xcarchive",
      platformKey: "ios-arm64-xcarchive",
      typeLabel: "iOS (arm64) 未签名 XCArchive 归档",
    };
  }
  return null;
}

function parseSha256Sums(raw) {
  const map = new Map();
  for (const line of String(raw || "").split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const m = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(trimmed);
    if (!m) continue;
    const sha256 = m[1].toLowerCase();
    const name = m[2].trim();
    if (name) {
      map.set(name, sha256);
    }
  }
  return map;
}

function buildInstallerItemFromMetadata({ name, size, sha256 }) {
  const meta = classifyArtifact(name);
  if (!meta) return null;
  const normalizedSha = String(sha256 || "").trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(normalizedSha)) {
    return null;
  }
  const numSize = Number(size);
  if (!Number.isFinite(numSize) || numSize < 0) {
    return null;
  }
  const sizeMiB = (numSize / (1024 * 1024)).toFixed(2);
  return {
    name,
    platform: meta.platform,
    arch: meta.arch,
    platformKey: meta.platformKey,
    typeLabel: meta.typeLabel,
    installerKind: meta.installerKind,
    isUnsigned: name.toLowerCase().includes("unsigned"),
    size: numSize,
    sizeMiB,
    sha256: normalizedSha,
  };
}

function sortInstallers(items) {
  return [...items].sort((a, b) => {
    const pa = PLATFORM_ORDER.indexOf(a.platform);
    const pb = PLATFORM_ORDER.indexOf(b.platform);
    if (pa !== pb) return pa - pb;
    return a.name.localeCompare(b.name);
  });
}

function collectInstallers(artifactsDir) {
  if (!artifactsDir || !fs.existsSync(artifactsDir)) {
    return [];
  }
  const entries = fs
    .readdirSync(artifactsDir, { withFileTypes: true })
    .filter((d) => d.isFile() && classifyArtifact(d.name) !== null)
    .map((d) => d.name)
    .sort();

  const items = [];
  for (const name of entries) {
    const fullPath = path.join(artifactsDir, name);
    const buf = fs.readFileSync(fullPath);
    const sha256 = crypto.createHash("sha256").update(buf).digest("hex");
    const item = buildInstallerItemFromMetadata({
      name,
      size: buf.length,
      sha256,
    });
    if (item) {
      items.push(item);
    }
  }

  return sortInstallers(items);
}

function writeChecksumsFile(outDir, installers) {
  const sorted = sortInstallers(installers);
  const lines = sorted.map((item) => `${item.sha256}  ${item.name}`);
  if (lines.length > 0) {
    fs.writeFileSync(
      path.join(outDir, "SHA256SUMS.txt"),
      `${lines.join("\n")}\n`,
      "utf-8"
    );
  }
}

function writeUpdateManifest(
  artifactsDir,
  { version, tag, repo, pubDate, commitMarkdown, installers }
) {
  const effectiveRepo = (repo || "").trim() || "wy32428011/remote-desktop";
  const releaseBase = `https://github.com/${effectiveRepo}/releases`;
  const downloadBase = `${releaseBase}/download/${encodeURIComponent(tag)}`;

  const toPlatformAsset = (item) => ({
    url: `${downloadBase}/${encodeURIComponent(item.name)}`,
    filename: item.name,
    sha256: item.sha256,
    size: item.size,
    installer_kind: item.installerKind,
  });

  const platforms = {};
  const chosenByKey = new Map();

  for (const item of installers) {
    if (!MANIFEST_INSTALLER_KINDS.has(item.installerKind)) {
      continue;
    }
    const existing = chosenByKey.get(item.platformKey);
    // Prefer signed artifacts over unsigned artifacts when mapping the same platform key
    if (!existing || (existing.isUnsigned && !item.isUnsigned)) {
      chosenByKey.set(item.platformKey, item);
      platforms[item.platformKey] = toPlatformAsset(item);
    }
  }

  const pickFirst = (...keys) => {
    for (const k of keys) {
      if (platforms[k]) return platforms[k];
    }
    return null;
  };

  // Convenience fallback aliases matching apps/desktop/src-tauri/src/updater.rs
  const winFallback = pickFirst("windows-x86_64-nsis", "windows-x86_64-msi");
  if (winFallback) {
    platforms["windows-x86_64"] = winFallback;
  }
  const macArmFallback = pickFirst("macos-aarch64-dmg", "macos-universal-dmg");
  if (macArmFallback) {
    platforms["macos-aarch64"] = macArmFallback;
  }
  const macX64Fallback = pickFirst("macos-x86_64-dmg", "macos-universal-dmg");
  if (macX64Fallback) {
    platforms["macos-x86_64"] = macX64Fallback;
  }
  const linuxFallback = pickFirst(
    "linux-x86_64-appimage",
    "linux-x86_64-deb",
    "linux-x86_64-rpm"
  );
  if (linuxFallback) {
    platforms["linux-x86_64"] = linuxFallback;
  }
  const androidFallback = pickFirst(
    "android-universal-apk",
    "android-aarch64-apk",
    "android-universal-aab"
  );
  if (androidFallback) {
    platforms["android-universal"] = androidFallback;
  }
  if (platforms["ios-arm64-ipa"]) {
    platforms["ios-arm64"] = platforms["ios-arm64-ipa"];
  }

  const manifest = {
    schema_version: 1,
    version,
    tag,
    pub_date: pubDate,
    release_url: `${releaseBase}/tag/${encodeURIComponent(tag)}`,
    notes: commitMarkdown.trim(),
    platforms,
  };

  fs.writeFileSync(
    path.join(artifactsDir, "latest.json"),
    `${JSON.stringify(manifest, null, 2)}\n`,
    "utf-8"
  );
}

function updateChangelog(changelogPath, version, today, commitMarkdown, compareLine) {
  const header = "# Changelog\n\n本文件记录 RemoteDesktop 的版本发布历史与每次更新内容（由 GitHub Actions 自动维护）。\n";
  const existing = fs.existsSync(changelogPath)
    ? fs.readFileSync(changelogPath, "utf-8")
    : header;

  const entryMarker = `## [v${version}]`;
  if (existing.includes(entryMarker)) {
    console.log(`${entryMarker} already exists in ${changelogPath}; skipping update.`);
    return;
  }

  const entryLines = [
    `## [v${version}] - ${today}`,
    "",
    commitMarkdown.trimEnd(),
    "",
    compareLine,
    "",
  ];
  const newEntry = `${entryLines.join("\n")}\n`;

  const firstReleaseIdx = existing.search(/^## \[/m);
  let nextContent;
  if (firstReleaseIdx !== -1) {
    nextContent =
      existing.slice(0, firstReleaseIdx).trimEnd() +
      "\n\n" +
      newEntry +
      existing.slice(firstReleaseIdx);
  } else {
    nextContent = existing.trimEnd() + "\n\n" + newEntry;
  }

  fs.writeFileSync(changelogPath, nextContent, "utf-8");
}

function renderReleaseArtifacts({
  version,
  tag,
  prevTag,
  repo,
  pubDate,
  commitMarkdown,
  installers,
  outDir,
  notesOutPath,
}) {
  const sorted = sortInstallers(installers);
  if (sorted.length === 0) {
    throw new Error(
      `No supported release packages (.exe/.msi/.dmg/.AppImage/.deb/.rpm/.apk/.aab/.ipa/.xcarchive.zip) found for ${tag}`
    );
  }

  const today = pubDate.slice(0, 10);
  writeChecksumsFile(outDir, sorted);
  writeUpdateManifest(outDir, {
    version,
    tag,
    repo,
    pubDate,
    commitMarkdown,
    installers: sorted,
  });

  const detectedPlatforms = PLATFORM_ORDER.filter((p) =>
    sorted.some((item) => item.platform === p)
  ).map((p) => PLATFORM_DISPLAY[p]);

  const compareLine = prevTag && repo
    ? `**完整变更对比**: https://github.com/${repo}/compare/${prevTag}...${tag}`
    : repo
      ? `**源码标签**: [\`${tag}\`](https://github.com/${repo}/tree/${tag})`
      : `**源码标签**: \`${tag}\``;

  const notesParts = [
    `## RemoteDesktop ${tag}`,
    "",
    `> 发布日期：${today} | 目标平台：${detectedPlatforms.join(" · ")}`,
    "",
    "### 更新内容",
    "",
    commitMarkdown.trimEnd(),
    "",
    "### 多平台安装包下载与校验 (SHA-256)",
    "",
    "| 平台 | 文件名 | 类型 | 大小 | SHA-256 |",
    "| :--- | :--- | :--- | :--- | :--- |",
  ];

  for (const item of sorted) {
    notesParts.push(
      `| ${PLATFORM_DISPLAY[item.platform]} | \`${item.name}\` | ${item.typeLabel} | \`${item.sizeMiB} MiB\` | \`${item.sha256}\` |`
    );
  }

  notesParts.push(
    "",
    "> 提示：完整校验文件 `SHA256SUMS.txt` 与多平台自动更新清单 `latest.json` 已附带在 Release 资产中。",
    "",
    compareLine,
    ""
  );

  fs.writeFileSync(notesOutPath, notesParts.join("\n"), "utf-8");
  return { compareLine, today, detectedPlatforms, sorted };
}

function cmdTarget(args) {
  const opts = parseCliArgs(args);
  const rawVersion = (opts.version || "").trim();
  const version = rawVersion || readWorkspaceCargoVersion("Cargo.toml");
  parseSemver(version);

  const tag = `v${version}`;
  const rawPrevTag = (opts["prev-tag"] || "").trim();
  const prevTag = rawPrevTag || findPrevSemverTag(version);

  setOutputs({
    version,
    tag,
    prev_tag: prevTag,
    needs_bump: isWorkspaceVersionSynced(version) ? "false" : "true",
  });
}

function cmdChangelog(args) {
  const opts = parseCliArgs(args);
  const version = (opts.version || "").trim();
  parseSemver(version);

  const prevTag = (opts["prev-tag"] || "").trim() || findPrevSemverTag(version);
  const repo = (opts.repo || "").trim();
  const changelogPath = (opts.changelog || "CHANGELOG.md").trim();
  const tag = `v${version}`;
  const today = new Date().toISOString().slice(0, 10);
  const commits = getCommits(prevTag);
  const commitMarkdown = renderCommitSections(commits, repo);
  const compareLine = prevTag && repo
    ? `**完整变更对比**: https://github.com/${repo}/compare/${prevTag}...${tag}`
    : repo
      ? `**源码标签**: [\`${tag}\`](https://github.com/${repo}/tree/${tag})`
      : `**源码标签**: \`${tag}\``;

  updateChangelog(changelogPath, version, today, commitMarkdown, compareLine);
  console.log(`Updated ${changelogPath} for ${tag}`);
}

function cmdNotes(args) {
  const opts = parseCliArgs(args);
  const version = (opts.version || "").trim();
  parseSemver(version);

  const prevTag = (opts["prev-tag"] || "").trim() || findPrevSemverTag(version);
  const repo = (opts.repo || "").trim();
  const artifactsDir = (opts["artifacts-dir"] || "").trim();
  const outPath = (opts.out || "release-notes.md").trim();
  const changelogPath = (opts.changelog || "CHANGELOG.md").trim();
  const skipChangelog = opts["skip-changelog"] === "true";

  const tag = `v${version}`;
  const pubDate = new Date().toISOString();
  const commits = getCommits(prevTag);
  const commitMarkdown = renderCommitSections(commits, repo);
  const installers = collectInstallers(artifactsDir);

  if (installers.length === 0) {
    throw new Error(
      `No supported release packages (.exe/.msi/.dmg/.AppImage/.deb/.rpm/.apk/.aab/.ipa/.xcarchive.zip) found in ${artifactsDir}`
    );
  }

  const { compareLine, today } = renderReleaseArtifacts({
    version,
    tag,
    prevTag,
    repo,
    pubDate,
    commitMarkdown,
    installers,
    outDir: artifactsDir,
    notesOutPath: outPath,
  });

  if (!skipChangelog) {
    updateChangelog(changelogPath, version, today, commitMarkdown, compareLine);
    console.log(`Generated ${outPath} and updated ${changelogPath} for ${tag}`);
  } else {
    console.log(`Generated ${outPath} and latest.json for ${tag} (changelog skipped)`);
  }
}

function remoteTagExists(tag) {
  const out = runGit(["ls-remote", "--tags", "origin", `refs/tags/${tag}`]);
  return out.trim().length > 0;
}

function ensureRemoteTagExists(tag, targetSha) {
  if (remoteTagExists(tag)) {
    return;
  }
  if (!tagExists(tag)) {
    const args = targetSha
      ? ["tag", "-a", tag, targetSha, "-m", `Release ${tag}`]
      : ["tag", "-a", tag, "-m", `Release ${tag}`];
    runGit(args);
  }
  try {
    runGit(["push", "origin", tag]);
  } catch (err) {
    if (!remoteTagExists(tag)) {
      throw new Error(`Failed to push tag ${tag}: ${formatExecError(err)}`);
    }
  }
}

function fetchReleaseByTag(repo, tag) {
  try {
    return runGhJson(["api", `repos/${repo}/releases/tags/${encodeURIComponent(tag)}`]);
  } catch (err) {
    const text = formatExecError(err);
    if (text.includes("404") || text.includes("Not Found")) {
      return null;
    }
    throw err;
  }
}

async function resolveRemoteSha256Sums(release) {
  const sumsAsset = (release?.assets || []).find(
    (a) => a && a.name === "SHA256SUMS.txt" && a.browser_download_url
  );
  if (!sumsAsset) {
    return new Map();
  }
  try {
    const headers = { "User-Agent": "RemoteDesktop-Release-Script" };
    if (process.env.GH_TOKEN) {
      headers.Authorization = `Bearer ${process.env.GH_TOKEN}`;
    }
    const resp = await fetch(sumsAsset.browser_download_url, { headers });
    if (!resp.ok) {
      return new Map();
    }
    const text = await resp.text();
    return parseSha256Sums(text);
  } catch {
    return new Map();
  }
}

async function collectMergedRemoteInstallers(release, localByName) {
  const merged = new Map();
  let remoteSumsCache = null;

  for (const asset of release?.assets || []) {
    if (!asset || !asset.name) continue;
    if (asset.state && asset.state !== "uploaded") continue;
    if (!classifyArtifact(asset.name)) continue;

    let sha256 = "";
    const localItem = localByName.get(asset.name);
    if (localItem && Number(asset.size) === localItem.size) {
      sha256 = localItem.sha256;
    } else if (typeof asset.digest === "string" && /^sha256:[0-9a-fA-F]{64}$/i.test(asset.digest.trim())) {
      sha256 = asset.digest.trim().slice("sha256:".length).toLowerCase();
    } else {
      if (remoteSumsCache === null) {
        remoteSumsCache = await resolveRemoteSha256Sums(release);
      }
      sha256 = remoteSumsCache.get(asset.name) || "";
    }

    const item = buildInstallerItemFromMetadata({
      name: asset.name,
      size: asset.size,
      sha256,
    });
    if (item) {
      merged.set(item.name, item);
    }
  }

  for (const [name, item] of localByName.entries()) {
    if (!merged.has(name)) {
      merged.set(name, item);
    }
  }

  return sortInstallers([...merged.values()]);
}

function buildInstallersFingerprint(installers) {
  return sortInstallers(installers)
    .map((item) => `${item.name}:${item.size}:${item.sha256}`)
    .join("|");
}

async function cmdUpsertRelease(args) {
  const opts = parseCliArgs(args);
  const version = (opts.version || "").trim() || readWorkspaceCargoVersion("Cargo.toml");
  parseSemver(version);

  const repo = (opts.repo || process.env.GITHUB_REPOSITORY || "").trim() || "wy32428011/remote-desktop";
  const artifactsDir = (opts["artifacts-dir"] || "release-artifacts").trim();
  const prevTag = (opts["prev-tag"] || "").trim() || findPrevSemverTag(version);
  const refSha = (opts["ref-sha"] || "").trim();
  const tag = `v${version}`;

  if (!process.env.GH_TOKEN && !process.env.GITHUB_TOKEN) {
    throw new Error("GH_TOKEN or GITHUB_TOKEN is required for upsert-release.");
  }

  const localInstallers = collectInstallers(artifactsDir);
  if (localInstallers.length === 0) {
    throw new Error(
      `No supported release packages (.exe/.msi/.dmg/.AppImage/.deb/.rpm/.apk/.aab/.ipa/.xcarchive.zip) found in ${artifactsDir}`
    );
  }

  const localByName = new Map(localInstallers.map((item) => [item.name, item]));
  const localPackagePaths = localInstallers.map((item) => path.join(artifactsDir, item.name));

  ensureRemoteTagExists(tag, refSha);

  const commits = getCommits(prevTag);
  const commitMarkdown = renderCommitSections(commits, repo);
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `rd-release-${version}-`));

  try {
    let release = fetchReleaseByTag(repo, tag);
    if (!release) {
      const initialPubDate = new Date().toISOString();
      const initialNotesPath = path.join(tmpDir, "release-notes.md");
      renderReleaseArtifacts({
        version,
        tag,
        prevTag,
        repo,
        pubDate: initialPubDate,
        commitMarkdown,
        installers: localInstallers,
        outDir: tmpDir,
        notesOutPath: initialNotesPath,
      });

      try {
        runGh([
          "release",
          "create",
          tag,
          ...localPackagePaths,
          path.join(tmpDir, "SHA256SUMS.txt"),
          path.join(tmpDir, "latest.json"),
          "--repo",
          repo,
          "--latest",
          "--title",
          `RemoteDesktop ${tag}`,
          "--notes-file",
          initialNotesPath,
        ]);
        console.log(`Created release ${tag} with initial platform assets.`);
      } catch (err) {
        console.warn(`Concurrent release create conflict or retry needed: ${formatExecError(err)}`);
        release = fetchReleaseByTag(repo, tag);
        if (!release) {
          throw err;
        }
        runGh([
          "release",
          "upload",
          tag,
          ...localPackagePaths,
          "--repo",
          repo,
          "--clobber",
        ]);
      }
    } else {
      runGh([
        "release",
        "upload",
        tag,
        ...localPackagePaths,
        "--repo",
        repo,
        "--clobber",
      ]);
      console.log(`Uploaded ${localPackagePaths.length} platform asset(s) to existing release ${tag}.`);
    }

    const maxAttempts = 5;
    for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
      const currentRelease = fetchReleaseByTag(repo, tag);
      if (!currentRelease) {
        throw new Error(`Release ${tag} disappeared during metadata merge.`);
      }

      const mergedInstallers = await collectMergedRemoteInstallers(currentRelease, localByName);
      const fingerprint = buildInstallersFingerprint(mergedInstallers);
      const pubDate = currentRelease.published_at || currentRelease.created_at || new Date().toISOString();
      const mergedNotesPath = path.join(tmpDir, "release-notes.md");

      const { detectedPlatforms } = renderReleaseArtifacts({
        version,
        tag,
        prevTag,
        repo,
        pubDate,
        commitMarkdown,
        installers: mergedInstallers,
        outDir: tmpDir,
        notesOutPath: mergedNotesPath,
      });

      runGh([
        "release",
        "upload",
        tag,
        path.join(tmpDir, "SHA256SUMS.txt"),
        path.join(tmpDir, "latest.json"),
        "--repo",
        repo,
        "--clobber",
      ]);
      runGh([
        "release",
        "edit",
        tag,
        "--repo",
        repo,
        "--title",
        `RemoteDesktop ${tag}`,
        "--notes-file",
        mergedNotesPath,
        "--latest",
      ]);

      await sleepMs(1500 + Math.floor(Math.random() * 1000));

      const verifyRelease = fetchReleaseByTag(repo, tag);
      const verifyInstallers = await collectMergedRemoteInstallers(verifyRelease, new Map());
      const verifyFingerprint = buildInstallersFingerprint(verifyInstallers);

      if (verifyFingerprint === fingerprint || attempt === maxAttempts) {
        console.log(
          `Synchronized release ${tag} (${verifyInstallers.length} packages across [${detectedPlatforms.join(", ")}]) on attempt ${attempt}.`
        );
        break;
      }

      console.log(
        `Detected concurrent release update on ${tag} (attempt ${attempt}/${maxAttempts}), re-merging...`
      );
      await sleepMs(1500 + Math.floor(Math.random() * 1000));
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  const [subcommand, ...rest] = process.argv.slice(2);
  switch (subcommand) {
    case "plan":
      cmdPlan();
      break;
    case "bump":
      cmdBump(rest);
      break;
    case "target":
      cmdTarget(rest);
      break;
    case "changelog":
      cmdChangelog(rest);
      break;
    case "notes":
      cmdNotes(rest);
      break;
    case "upsert-release":
      await cmdUpsertRelease(rest);
      break;
    default:
      console.error(
        "Usage: node .github/scripts/release.mjs <plan|bump|target|changelog|notes|upsert-release> [options]"
      );
      process.exit(1);
  }
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
