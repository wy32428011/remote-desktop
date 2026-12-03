#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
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
  const checksumLines = [];

  for (const name of entries) {
    const meta = classifyArtifact(name);
    if (!meta) continue;
    const fullPath = path.join(artifactsDir, name);
    const buf = fs.readFileSync(fullPath);
    const sha256 = crypto.createHash("sha256").update(buf).digest("hex");
    const sizeMiB = (buf.length / (1024 * 1024)).toFixed(2);
    items.push({
      name,
      platform: meta.platform,
      arch: meta.arch,
      platformKey: meta.platformKey,
      typeLabel: meta.typeLabel,
      installerKind: meta.installerKind,
      isUnsigned: name.toLowerCase().includes("unsigned"),
      size: buf.length,
      sizeMiB,
      sha256,
    });
    checksumLines.push(`${sha256}  ${name}`);
  }

  items.sort((a, b) => {
    const pa = PLATFORM_ORDER.indexOf(a.platform);
    const pb = PLATFORM_ORDER.indexOf(b.platform);
    if (pa !== pb) return pa - pb;
    return a.name.localeCompare(b.name);
  });

  if (checksumLines.length > 0) {
    fs.writeFileSync(
      path.join(artifactsDir, "SHA256SUMS.txt"),
      `${checksumLines.join("\n")}\n`,
      "utf-8"
    );
  }

  return items;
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

function cmdNotes(args) {
  const opts = parseCliArgs(args);
  const version = (opts.version || "").trim();
  parseSemver(version);

  const prevTag = (opts["prev-tag"] || "").trim();
  const repo = (opts.repo || "").trim();
  const artifactsDir = (opts["artifacts-dir"] || "").trim();
  const outPath = (opts.out || "release-notes.md").trim();
  const changelogPath = (opts.changelog || "CHANGELOG.md").trim();
  const skipChangelog = opts["skip-changelog"] === "true";

  const tag = `v${version}`;
  const pubDate = new Date().toISOString();
  const today = pubDate.slice(0, 10);
  const commits = getCommits(prevTag);
  const commitMarkdown = renderCommitSections(commits, repo);
  const installers = collectInstallers(artifactsDir);

  if (installers.length === 0) {
    throw new Error(
      `No supported release packages (.exe/.msi/.dmg/.AppImage/.deb/.rpm/.apk/.aab/.ipa/.xcarchive.zip) found in ${artifactsDir}`
    );
  }

  writeUpdateManifest(artifactsDir, {
    version,
    tag,
    repo,
    pubDate,
    commitMarkdown,
    installers,
  });

  const detectedPlatforms = PLATFORM_ORDER.filter((p) =>
    installers.some((item) => item.platform === p)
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

  for (const item of installers) {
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

  fs.writeFileSync(outPath, notesParts.join("\n"), "utf-8");
  if (!skipChangelog) {
    updateChangelog(changelogPath, version, today, commitMarkdown, compareLine);
    console.log(`Generated ${outPath} and updated ${changelogPath} for ${tag}`);
  } else {
    console.log(`Generated ${outPath} and latest.json for ${tag} (changelog skipped)`);
  }
}

function main() {
  const [subcommand, ...rest] = process.argv.slice(2);
  switch (subcommand) {
    case "plan":
      cmdPlan();
      break;
    case "bump":
      cmdBump(rest);
      break;
    case "notes":
      cmdNotes(rest);
      break;
    default:
      console.error("Usage: node .github/scripts/release.mjs <plan|bump|notes> [options]");
      process.exit(1);
  }
}

try {
  main();
} catch (err) {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
}
