#!/usr/bin/env pwsh
<#
.SYNOPSIS
  RemoteDesktop Windows/Android 本地一键打包入口（封装 scripts/package.mjs）
.EXAMPLE
  .\scripts\package.ps1 doctor
  .\scripts\package.ps1 build -Platform windows
  .\scripts\package.ps1 build -Platform android -Arch aarch64
  .\scripts\package.ps1 build -Platform all
#>
param(
    [Parameter(Position = 0)]
    [ValidateSet("doctor", "build", "help")]
    [string]$Command = "help",

    [Alias("p")]
    [ValidateSet("all", "windows", "macos", "linux", "android", "ios")]
    [string]$Platform = "all",

    [Alias("a")]
    [string]$Arch = "",

    [Alias("o")]
    [string]$Out = "",

    [switch]$DebugBuild,
    [switch]$DryRun,
    [switch]$SkipFrontend,
    [switch]$AndroidApkOnly,
    [switch]$AndroidAabOnly
)

$ErrorActionPreference = "Stop"
$scriptPath = Join-Path $PSScriptRoot "package.mjs"
$nodeArgs = @($scriptPath, $Command, "--platform", $Platform)

if ($Arch) { $nodeArgs += @("--arch", $Arch) }
if ($Out) { $nodeArgs += @("--out", $Out) }
if ($DebugBuild) { $nodeArgs += "--debug" }
if ($DryRun) { $nodeArgs += "--dry-run" }
if ($SkipFrontend) { $nodeArgs += "--skip-frontend" }
if ($AndroidApkOnly) { $nodeArgs += "--android-apk" }
if ($AndroidAabOnly) { $nodeArgs += "--android-aab" }

& node @nodeArgs
exit $LASTEXITCODE
