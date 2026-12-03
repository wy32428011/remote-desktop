#!/usr/bin/env node
/**
 * RemoteDesktop 统一五端跨平台打包程序
 * 支持平台：Windows (NSIS/MSI/Portable)、macOS (DMG/APP)、Linux (AppImage/DEB/RPM)、
 *          Android (APK/AAB)、iOS (IPA/XCArchive)
 *
 * 用法示例：
 *   node scripts/package.mjs doctor
 *   node scripts/package.mjs build --platform windows
 *   node scripts/package.mjs build --platform android --arch aarch64
 *   node scripts/package.mjs build --platform macos --arch universal
 *   node scripts/package.mjs build --platform linux
 *   node scripts/package.mjs build --platform ios
 *   node scripts/package.mjs build --platform all
 */

import { execFileSync, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..");
const DESKTOP_DIR = path.join(REPO_ROOT, "apps", "desktop");
const TAURI_DIR = path.join(DESKTOP_DIR, "src-tauri");
const TARGET_DIR = path.join(REPO_ROOT, "target");

const ALL_PLATFORMS = ["windows", "macos", "linux", "android", "ios"];
const HOST_OS =
  process.platform === "win32"
    ? "windows"
    : process.platform === "darwin"
      ? "macos"
      : "linux";

function readVersion() {
  const pkg = JSON.parse(fs.readFileSync(path.join(DESKTOP_DIR, "package.json"), "utf-8"));
  return pkg.version;
}

function commandExists(cmd) {
  const probe = process.platform === "win32" ? "where" : "which";
  const res = spawnSync(probe, [cmd], { stdio: "pipe", encoding: "utf-8" });
  if (res.status === 0 && res.stdout.trim()) {
    return res.stdout.trim().split(/\r?\n/)[0].trim();
  }
  return null;
}

function getInstalledRustTargets() {
  const res = spawnSync("rustup", ["target", "list", "--installed"], {
    stdio: "pipe",
    encoding: "utf-8",
  });
  if (res.status !== 0) return [];
  return res.stdout
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function detectJavaHome() {
  if (process.env.JAVA_HOME && fs.existsSync(process.env.JAVA_HOME)) {
    return process.env.JAVA_HOME;
  }
  const javaBin = commandExists("java");
  if (javaBin) {
    try {
      const real = fs.realpathSync(javaBin);
      const home = path.resolve(path.dirname(real), "..");
      if (fs.existsSync(path.join(home, "bin"))) {
        return home;
      }
    } catch {
      // ignore
    }
  }
  return null;
}

function detectAndroidSdkAndNdk() {
  const sdkCandidates = [
    process.env.ANDROID_HOME,
    process.env.ANDROID_SDK_ROOT,
    process.platform === "win32" && process.env.LOCALAPPDATA
      ? path.join(process.env.LOCALAPPDATA, "Android", "Sdk")
      : null,
    process.platform === "darwin" ? path.join(os.homedir(), "Library", "Android", "sdk") : null,
    path.join(os.homedir(), "Android", "Sdk"),
  ].filter(Boolean);

  const androidHome = sdkCandidates.find((p) => fs.existsSync(p)) || null;
  let ndkHome =
    process.env.NDK_HOME && fs.existsSync(process.env.NDK_HOME)
      ? process.env.NDK_HOME
      : process.env.ANDROID_NDK_HOME && fs.existsSync(process.env.ANDROID_NDK_HOME)
        ? process.env.ANDROID_NDK_HOME
        : null;

  if (!ndkHome && androidHome) {
    const ndkRoot = path.join(androidHome, "ndk");
    if (fs.existsSync(ndkRoot)) {
      const versions = fs
        .readdirSync(ndkRoot, { withFileTypes: true })
        .filter((d) => d.isDirectory())
        .map((d) => d.name)
        .sort()
        .reverse();
      if (versions.length > 0) {
        ndkHome = path.join(ndkRoot, versions[0]);
      }
    }
  }

  return { androidHome, ndkHome };
}

function ensureRustTargets(targets, dryRun) {
  const installed = new Set(getInstalledRustTargets());
  const missing = targets.filter((t) => !installed.has(t));
  if (missing.length === 0) return;
  console.log(`[rustup] 安装缺失目标三元组: ${missing.join(", ")}`);
  runCmd("rustup", ["target", "add", ...missing], { cwd: REPO_ROOT, dryRun });
}

function runCmd(cmd, args, { cwd = REPO_ROOT, env = process.env, dryRun = false } = {}) {
  const pretty = `${cmd} ${args.map((a) => (a.includes(" ") ? `"${a}"` : a)).join(" ")}`;
  console.log(`$ (${path.relative(REPO_ROOT, cwd) || "."}) ${pretty}`);
  if (dryRun) {
    return;
  }
  const useShell = process.platform === "win32" && /\.(cmd|bat)$/i.test(cmd);
  const res = spawnSync(cmd, args, {
    cwd,
    env,
    stdio: "inherit",
    shell: useShell || (process.platform === "win32" && cmd === "pnpm"),
  });
  if (res.error) {
    throw res.error;
  }
  if (res.status !== 0) {
    throw new Error(`命令执行失败 (exit=${res.status}): ${pretty}`);
  }
}

function walkFiles(dir, predicate) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkFiles(full, predicate));
    } else if (entry.isFile() && predicate(full, entry.name)) {
      out.push(full);
    }
  }
  return out;
}

function copyUniqueArtifacts(files, outDir, prefix = "") {
  fs.mkdirSync(outDir, { recursive: true });
  const copied = [];
  for (const src of files) {
    const base = path.basename(src);
    const destName = prefix && !base.startsWith(prefix) ? `${prefix}${base}` : base;
    const dest = path.join(outDir, destName);
    fs.copyFileSync(src, dest);
    copied.push(dest);
  }
  return copied;
}

function parseArgs(argv) {
  const opts = {
    command: argv[0] || "help",
    platform: "all",
    arch: "",
    out: "",
    debug: false,
    dryRun: false,
    skipFrontend: false,
    iosExportMethod: process.env.IOS_EXPORT_METHOD || "ad-hoc",
    iosUnsigned: process.env.IOS_UNSIGNED_ARCHIVE === "1",
    androidFormats: "both", // apk | aab | both
  };

  for (let i = 1; i < argv.length; i += 1) {
    const tok = argv[i];
    if (tok === "--platform" || tok === "-p") {
      opts.platform = (argv[++i] || "all").toLowerCase();
    } else if (tok === "--arch" || tok === "-a") {
      opts.arch = (argv[++i] || "").toLowerCase();
    } else if (tok === "--out" || tok === "-o") {
      opts.out = argv[++i] || "";
    } else if (tok === "--debug") {
      opts.debug = true;
    } else if (tok === "--dry-run") {
      opts.dryRun = true;
    } else if (tok === "--skip-frontend") {
      opts.skipFrontend = true;
    } else if (tok === "--android-apk") {
      opts.androidFormats = "apk";
    } else if (tok === "--android-aab") {
      opts.androidFormats = "aab";
    } else if (tok === "--ios-export-method") {
      opts.iosExportMethod = argv[++i] || "ad-hoc";
    } else if (tok === "--ios-unsigned") {
      opts.iosUnsigned = true;
    }
  }
  return opts;
}

function cmdDoctor(targetPlatform) {
  const version = readVersion();
  const rustTargets = getInstalledRustTargets();
  const javaHome = detectJavaHome();
  const { androidHome, ndkHome } = detectAndroidSdkAndNdk();
  const hasXcode = HOST_OS === "macos" && Boolean(commandExists("xcodebuild"));
  const hasPnpm = Boolean(commandExists("pnpm"));
  const hasCargo = Boolean(commandExists("cargo"));

  console.log(`\n=== RemoteDesktop v${version} 多平台打包环境诊断 ===`);
  console.log(`宿主机: ${HOST_OS} (${process.arch}) | Node ${process.version}`);
  console.log(`基础工具: cargo=${hasCargo ? "OK" : "缺失"} | pnpm=${hasPnpm ? "OK" : "缺失"}`);
  console.log(`已安装 Rust Targets: ${rustTargets.join(", ") || "(无)"}`);
  console.log(`Java JDK: ${javaHome || "未检测到"}`);
  console.log(`Android SDK: ${androidHome || "未检测到"}`);
  console.log(`Android NDK: ${ndkHome || "未检测到"}`);
  if (HOST_OS === "macos") {
    console.log(`Xcode CLI: ${hasXcode ? "OK" : "未检测到"}`);
  }

  const checkList = targetPlatform === "all" ? ALL_PLATFORMS : [targetPlatform];
  console.log("\n--- 五端本地构建就绪度 ---");
  for (const p of checkList) {
    if (p === "windows") {
      const ok = HOST_OS === "windows" && hasCargo && hasPnpm;
      console.log(
        `[windows] ${ok ? "✅ 就绪" : "⚠️ 需在 Windows 环境或 GitHub Actions (windows-latest) 构建"} -> NSIS (.exe) + MSI (.msi)`
      );
    } else if (p === "macos") {
      const ok = HOST_OS === "macos" && hasXcode && hasCargo && hasPnpm;
      console.log(
        `[macos]   ${ok ? "✅ 就绪" : "⚠️ 需在 macOS + Xcode 环境或 GitHub Actions (macos-latest) 构建"} -> DMG (.dmg) + APP (.app.tar.gz)`
      );
    } else if (p === "linux") {
      const ok = HOST_OS === "linux" && hasCargo && hasPnpm;
      console.log(
        `[linux]   ${ok ? "✅ 就绪" : "⚠️ 需在 Linux / WSL2 或 GitHub Actions (ubuntu-22.04) 构建"} -> AppImage + DEB + RPM`
      );
    } else if (p === "android") {
      const ok = Boolean(hasCargo && hasPnpm && javaHome && androidHome && ndkHome);
      console.log(
        `[android] ${ok ? "✅ 就绪 (支持本地直出)" : "❌ 缺少 JDK17 / Android SDK / NDK"} -> APK (.apk) + AAB (.aab)`
      );
      if (ok && !rustTargets.includes("aarch64-linux-android")) {
        console.log(
          "          提示: 构建时会自动执行 `rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android`"
        );
      }
    } else if (p === "ios") {
      const ok = HOST_OS === "macos" && hasXcode && hasCargo && hasPnpm;
      console.log(
        `[ios]     ${ok ? "✅ 就绪" : "⚠️ Apple 限制需在 macOS + Xcode 或 GitHub Actions (macos-latest) 构建"} -> IPA (.ipa) / XCArchive`
      );
    }
  }
  console.log("");
}

function buildWindows(opts, outDir, version) {
  if (HOST_OS !== "windows") {
    throw new Error("Windows 安装包（NSIS/MSI）必须在 Windows 宿主机或 windows-latest CI 上构建");
  }
  const args = ["--dir", DESKTOP_DIR, "tauri", "build", "--bundles", "nsis,msi"];
  if (opts.debug) args.push("--debug");
  runCmd("pnpm", args, { cwd: REPO_ROOT, dryRun: opts.dryRun });

  if (opts.dryRun) return [];
  const profileDir = opts.debug ? "debug" : "release";
  const bundleRoot = path.join(TARGET_DIR, profileDir, "bundle");
  const nsis = walkFiles(path.join(bundleRoot, "nsis"), (_, n) => n.toLowerCase().endsWith(".exe"));
  const msi = walkFiles(path.join(bundleRoot, "msi"), (_, n) => n.toLowerCase().endsWith(".msi"));
  const copied = copyUniqueArtifacts([...nsis, ...msi], outDir);
  if (copied.length === 0) {
    throw new Error(`未在 ${bundleRoot} 找到 Windows NSIS/MSI 产物`);
  }
  console.log(`[windows] v${version} 打包完成 (${copied.length} 个文件)`);
  return copied;
}

function buildMacos(opts, outDir, version) {
  if (HOST_OS !== "macos") {
    throw new Error("macOS 安装包（DMG/APP）必须在 macOS + Xcode 宿主机或 macos-latest CI 上构建");
  }
  const arch = opts.arch || "universal";
  let tauriTarget;
  if (arch === "universal") {
    ensureRustTargets(["aarch64-apple-darwin", "x86_64-apple-darwin"], opts.dryRun);
    tauriTarget = "universal-apple-darwin";
  } else if (arch === "arm64" || arch === "aarch64") {
    ensureRustTargets(["aarch64-apple-darwin"], opts.dryRun);
    tauriTarget = "aarch64-apple-darwin";
  } else if (arch === "x64" || arch === "x86_64") {
    ensureRustTargets(["x86_64-apple-darwin"], opts.dryRun);
    tauriTarget = "x86_64-apple-darwin";
  } else {
    throw new Error(`不支持的 macOS 架构参数: ${arch}（支持 universal / arm64 / x64）`);
  }

  const args = [
    "--dir",
    DESKTOP_DIR,
    "tauri",
    "build",
    "--target",
    tauriTarget,
    "--bundles",
    "dmg,app",
  ];
  if (opts.debug) args.push("--debug");
  runCmd("pnpm", args, { cwd: REPO_ROOT, dryRun: opts.dryRun });

  if (opts.dryRun) return [];
  const profileDir = opts.debug ? "debug" : "release";
  const bundleRoot = path.join(TARGET_DIR, tauriTarget, profileDir, "bundle");
  const dmgs = walkFiles(path.join(bundleRoot, "dmg"), (_, n) => n.toLowerCase().endsWith(".dmg"));
  const copied = copyUniqueArtifacts(dmgs, outDir);
  console.log(`[macos:${arch}] v${version} 打包完成 (${copied.length} 个文件)`);
  return copied;
}

function buildLinux(opts, outDir, version) {
  if (HOST_OS !== "linux") {
    throw new Error("Linux 安装包（AppImage/DEB/RPM）必须在 Linux / WSL2 或 ubuntu CI 上构建");
  }
  const args = ["--dir", DESKTOP_DIR, "tauri", "build", "--bundles", "appimage,deb,rpm"];
  if (opts.debug) args.push("--debug");
  runCmd("pnpm", args, { cwd: REPO_ROOT, dryRun: opts.dryRun });

  if (opts.dryRun) return [];
  const profileDir = opts.debug ? "debug" : "release";
  const bundleRoot = path.join(TARGET_DIR, profileDir, "bundle");
  const artifacts = walkFiles(bundleRoot, (_, n) => /\.(AppImage|deb|rpm)$/i.test(n));
  const copied = copyUniqueArtifacts(artifacts, outDir);
  if (copied.length === 0) {
    throw new Error(`未在 ${bundleRoot} 找到 Linux AppImage/DEB/RPM 产物`);
  }
  console.log(`[linux] v${version} 打包完成 (${copied.length} 个文件)`);
  return copied;
}

function buildAndroid(opts, outDir, version) {
  const javaHome = detectJavaHome();
  const { androidHome, ndkHome } = detectAndroidSdkAndNdk();
  if (!javaHome || !androidHome || !ndkHome) {
    throw new Error(
      `Android 打包环境不完整: JAVA_HOME=${javaHome || "缺失"}, ANDROID_HOME=${androidHome || "缺失"}, NDK_HOME=${ndkHome || "缺失"}`
    );
  }

  const arch = opts.arch || "aarch64";
  const targetMap = {
    aarch64: { rust: ["aarch64-linux-android"], tauri: ["aarch64"] },
    arm64: { rust: ["aarch64-linux-android"], tauri: ["aarch64"] },
    armv7: { rust: ["armv7-linux-androideabi"], tauri: ["armv7"] },
    x86_64: { rust: ["x86_64-linux-android"], tauri: ["x86_64"] },
    universal: {
      rust: [
        "aarch64-linux-android",
        "armv7-linux-androideabi",
        "x86_64-linux-android",
      ],
      tauri: ["aarch64", "armv7", "x86_64"],
    },
  };
  const chosen = targetMap[arch];
  if (!chosen) {
    throw new Error(`不支持的 Android 架构: ${arch}（支持 aarch64 / armv7 / x86_64 / universal）`);
  }

  ensureRustTargets(chosen.rust, opts.dryRun);

  const env = {
    ...process.env,
    JAVA_HOME: javaHome,
    ANDROID_HOME: androidHome,
    ANDROID_SDK_ROOT: androidHome,
    NDK_HOME: ndkHome,
    ANDROID_NDK_HOME: ndkHome,
  };

  const androidGenDir = path.join(TAURI_DIR, "gen", "android");
  if (!fs.existsSync(androidGenDir)) {
    console.log("[android] 首次初始化 Tauri Android 原生工程 (src-tauri/gen/android)...");
    runCmd("pnpm", ["--dir", DESKTOP_DIR, "tauri", "android", "init", "--ci"], {
      cwd: REPO_ROOT,
      env,
      dryRun: opts.dryRun,
    });
  }

  const args = ["--dir", DESKTOP_DIR, "tauri", "android", "build", "--ci"];
  for (const t of chosen.tauri) {
    args.push("--target", t);
  }
  if (opts.androidFormats === "apk") {
    args.push("--apk");
  } else if (opts.androidFormats === "aab") {
    args.push("--aab");
  } else {
    args.push("--apk", "--aab");
  }
  if (opts.debug) {
    args.push("--debug");
  }

  runCmd("pnpm", args, { cwd: REPO_ROOT, env, dryRun: opts.dryRun });

  if (opts.dryRun) return [];
  const outputsRoot = path.join(androidGenDir, "app", "build", "outputs");
  const rawArtifacts = walkFiles(outputsRoot, (full, name) => {
    const lower = name.toLowerCase();
    if (!lower.endsWith(".apk") && !lower.endsWith(".aab")) return false;
    if (lower.includes("androidtest")) return false;
    return opts.debug ? full.includes("debug") : full.includes("release");
  });

  fs.mkdirSync(outDir, { recursive: true });
  const copied = [];
  for (const src of rawArtifacts) {
    const ext = path.extname(src).toLowerCase();
    const base = path.basename(src, ext);
    const destName = `RemoteDesktop_${version}_android-${arch}_${base}${ext}`;
    const dest = path.join(outDir, destName);
    fs.copyFileSync(src, dest);
    copied.push(dest);
  }
  if (copied.length === 0) {
    throw new Error(`未在 ${outputsRoot} 找到 Android APK/AAB 产物`);
  }
  console.log(`[android:${arch}] v${version} 打包完成 (${copied.length} 个文件)`);
  return copied;
}

function buildIos(opts, outDir, version) {
  if (HOST_OS !== "macos") {
    throw new Error("iOS 安装包（IPA/XCArchive）按 Apple 要求必须在 macOS + Xcode 或 macos-latest CI 上构建");
  }
  ensureRustTargets(["aarch64-apple-ios", "aarch64-apple-ios-sim"], opts.dryRun);

  const iosGenDir = path.join(TAURI_DIR, "gen", "apple");
  if (!fs.existsSync(iosGenDir)) {
    console.log("[ios] 首次初始化 Tauri iOS 原生工程 (src-tauri/gen/apple)...");
    runCmd("pnpm", ["--dir", DESKTOP_DIR, "tauri", "ios", "init", "--ci"], {
      cwd: REPO_ROOT,
      dryRun: opts.dryRun,
    });
  }

  if (opts.iosUnsigned) {
    const xcodeproj = fs.existsSync(iosGenDir)
      ? fs.readdirSync(iosGenDir).find((n) => n.endsWith(".xcodeproj"))
      : "RemoteDesktop.xcodeproj";
    const xcodeprojPath = path.join(iosGenDir, xcodeproj || "RemoteDesktop.xcodeproj");
    let scheme = `${(xcodeproj || "RemoteDesktop.xcodeproj").replace(/\.xcodeproj$/, "")}_iOS`;
    if (!opts.dryRun && fs.existsSync(xcodeprojPath)) {
      const listRes = spawnSync("xcodebuild", ["-list", "-json", "-project", xcodeprojPath], {
        cwd: iosGenDir,
        encoding: "utf-8",
        stdio: "pipe",
      });
      if (listRes.status === 0 && listRes.stdout) {
        try {
          const parsed = JSON.parse(listRes.stdout);
          const schemes = parsed?.project?.schemes || [];
          const picked = schemes.find((s) => /ios/i.test(s)) || schemes[0];
          if (picked) scheme = picked;
        } catch {
          // fallback to default scheme name
        }
      }
    }
    const archivePath = path.join(iosGenDir, "build", `RemoteDesktop_${version}.xcarchive`);
    const configName = opts.debug ? "debug" : "release";
    runCmd(
      "xcodebuild",
      [
        "-project",
        xcodeprojPath,
        "-scheme",
        scheme,
        "-configuration",
        configName,
        "-sdk",
        "iphoneos",
        "-archivePath",
        archivePath,
        "archive",
        "CODE_SIGN_IDENTITY=",
        "CODE_SIGNING_REQUIRED=NO",
        "CODE_SIGNING_ALLOWED=NO",
      ],
      { cwd: iosGenDir, dryRun: opts.dryRun }
    );
    if (opts.dryRun) return [];
    fs.mkdirSync(outDir, { recursive: true });
    const zipDest = path.join(outDir, `RemoteDesktop_${version}_ios-arm64_unsigned.xcarchive.zip`);
    runCmd("ditto", ["-c", "-k", "--sequesterRsrc", "--keepParent", archivePath, zipDest], {
      cwd: REPO_ROOT,
      dryRun: false,
    });
    console.log(`[ios:unsigned] v${version} 归档完成 -> ${zipDest}`);
    return [zipDest];
  }

  const args = [
    "--dir",
    DESKTOP_DIR,
    "tauri",
    "ios",
    "build",
    "--ci",
    "--export-method",
    opts.iosExportMethod,
  ];
  if (opts.debug) {
    args.push("--debug");
  }
  runCmd("pnpm", args, { cwd: REPO_ROOT, dryRun: opts.dryRun });

  if (opts.dryRun) return [];
  const ipaFiles = walkFiles(path.join(iosGenDir, "build"), (_, n) => n.toLowerCase().endsWith(".ipa"));
  const copied = copyUniqueArtifacts(ipaFiles, outDir, `RemoteDesktop_${version}_ios-arm64_`);
  console.log(`[ios] v${version} 打包完成 (${copied.length} 个文件)`);
  return copied;
}

function writeChecksumsAndSummary(outDir) {
  const files = fs
    .readdirSync(outDir, { withFileTypes: true })
    .filter((d) => d.isFile() && d.name !== "SHA256SUMS.txt" && d.name !== "latest.json")
    .map((d) => d.name)
    .sort();
  if (files.length === 0) return;

  const lines = [];
  for (const name of files) {
    const buf = fs.readFileSync(path.join(outDir, name));
    const hash = crypto.createHash("sha256").update(buf).digest("hex");
    lines.push(`${hash}  ${name}`);
  }
  fs.writeFileSync(path.join(outDir, "SHA256SUMS.txt"), `${lines.join("\n")}\n`, "utf-8");
  console.log(`\n[校验] 已生成 ${path.join(outDir, "SHA256SUMS.txt")} (${files.length} 个产物)`);
}

function printHelp() {
  console.log(`RemoteDesktop 统一五端跨平台打包程序

用法:
  node scripts/package.mjs doctor [--platform all|windows|macos|linux|android|ios]
  node scripts/package.mjs build --platform <平台> [选项]

平台选项 (--platform / -p):
  windows   Windows x64 NSIS (.exe) + MSI (.msi)
  macos     macOS Universal/arm64/x64 DMG (.dmg) + APP
  linux     Linux AppImage + DEB + RPM
  android   Android APK + AAB（支持 Windows/macOS/Linux 本地直出）
  ios       iOS IPA（需 macOS + Xcode）
  all       自动构建当前宿主机支持的所有平台

常用选项:
  --arch <arch>               指定架构（macOS: universal/arm64/x64；Android: aarch64/armv7/x86_64/universal）
  --out <dir>                 指定输出目录（默认 dist-packages/v<version>）
  --android-apk / --android-aab 仅输出 APK 或仅输出 AAB（默认两者均输出）
  --ios-export-method <mode>  iOS 导出方式（ad-hoc / app-store-connect / debugging / release-testing）
  --ios-unsigned              iOS 无签名归档模式（生成 .xcarchive.zip，适用于无证书 CI 验证）
  --debug                     使用 Debug 构建模式
  --skip-frontend             跳过前端 pnpm build
  --dry-run                   仅演练打印将执行的命令，不执行实际编译
`);
}

function cmdBuild(opts) {
  const version = readVersion();
  const outDir = path.resolve(
    REPO_ROOT,
    opts.out || path.join("dist-packages", `v${version}`)
  );

  let targets;
  if (opts.platform === "all") {
    const { androidHome, ndkHome } = detectAndroidSdkAndNdk();
    const hasAndroid = Boolean(detectJavaHome() && androidHome && ndkHome);
    if (HOST_OS === "windows") {
      targets = hasAndroid ? ["windows", "android"] : ["windows"];
    } else if (HOST_OS === "macos") {
      targets = hasAndroid ? ["macos", "ios", "android"] : ["macos", "ios"];
    } else {
      targets = hasAndroid ? ["linux", "android"] : ["linux"];
    }
    console.log(`[all] 当前宿主机 (${HOST_OS}) 自动构建目标: ${targets.join(", ")}`);
  } else {
    if (!ALL_PLATFORMS.includes(opts.platform)) {
      throw new Error(`未知平台 "${opts.platform}"，可选值: ${ALL_PLATFORMS.join(", ")}, all`);
    }
    targets = [opts.platform];
  }

  if (!opts.skipFrontend) {
    runCmd("pnpm", ["--dir", DESKTOP_DIR, "build"], { cwd: REPO_ROOT, dryRun: opts.dryRun });
  }

  for (const p of targets) {
    console.log(`\n========== 开始打包平台: ${p} (v${version}) ==========`);
    if (p === "windows") buildWindows(opts, outDir, version);
    else if (p === "macos") buildMacos(opts, outDir, version);
    else if (p === "linux") buildLinux(opts, outDir, version);
    else if (p === "android") buildAndroid(opts, outDir, version);
    else if (p === "ios") buildIos(opts, outDir, version);
  }

  if (!opts.dryRun) {
    writeChecksumsAndSummary(outDir);
    try {
      execFileSync(
        process.execPath,
        [
          path.join(REPO_ROOT, ".github", "scripts", "release.mjs"),
          "notes",
          "--version",
          version,
          "--artifacts-dir",
          outDir,
          "--out",
          path.join(outDir, "release-notes.md"),
          "--skip-changelog",
        ],
        { cwd: REPO_ROOT, stdio: "inherit" }
      );
    } catch (err) {
      console.warn(`[warn] 生成多平台清单 latest.json 跳过: ${err.message}`);
    }
    console.log(`\n✅ 打包完成！输出目录: ${outDir}`);
  } else {
    console.log(`\n✅ [dry-run] 打包流程检查通过。目标输出目录: ${outDir}`);
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  switch (opts.command) {
    case "doctor":
      cmdDoctor(opts.platform);
      break;
    case "build":
      cmdBuild(opts);
      break;
    case "help":
    case "--help":
    case "-h":
      printHelp();
      break;
    default:
      console.error(`未知子命令: ${opts.command}`);
      printHelp();
      process.exit(1);
  }
}

try {
  main();
} catch (err) {
  console.error(`\n❌ 打包失败: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
}
