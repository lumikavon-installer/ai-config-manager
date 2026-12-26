[CmdletBinding()]
param([switch]$Desktop)

$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Join-Path $PSScriptRoot '..')
function Run-Checked([string]$Command, [string[]]$Arguments) {
  & $Command @Arguments
  if ($LASTEXITCODE -ne 0) { throw "$Command failed with exit code $LASTEXITCODE" }
}
Run-Checked 'npm.cmd' @('ci')
Run-Checked 'npm.cmd' @('test', '--', '--run')
Run-Checked 'npm.cmd' @('run', 'build')
Run-Checked 'cargo' @('test', '--locked')
Run-Checked 'cargo' @('test', '--locked', '--manifest-path=integrations/rust/Cargo.toml')
Run-Checked 'cargo' @('test', '--locked', '--manifest-path=src-tauri/settings-tests/Cargo.toml')
Run-Checked 'cargo' @('fmt', '--all', '--', '--check')
if ($Desktop) {
  Run-Checked 'cargo' @('test', '--locked', '-p', 'ai-config-manager')
} else {
  Write-Output 'Desktop tests skipped. Pass -Desktop to run them with native GUI dependencies installed.'
}
Write-Output 'Verification checks passed. See docs/acceptance.md for native OS acceptance.'
