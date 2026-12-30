param([ValidateSet('both','server','desktop','verify')][string]$Mode='both')
$ErrorActionPreference='Stop'
Set-Location $PSScriptRoot
$env:Path="$HOME\.cargo\bin;$env:Path"
if ((Test-Path "$HOME\.rustup\toolchains\stable-x86_64-pc-windows-gnu") -and (Test-Path C:\msys64\mingw64\bin\gcc.exe)) {
    $env:Path="C:\msys64\mingw64\bin;$env:Path"
    $env:RUSTUP_TOOLCHAIN='stable-x86_64-pc-windows-gnu'
}
if ($Mode -eq 'verify') {
    cargo check --workspace --locked
    if ($LASTEXITCODE) {exit $LASTEXITCODE}
    cargo test --workspace --locked
    if ($LASTEXITCODE) {exit $LASTEXITCODE}
}
cargo build --release --locked
if ($LASTEXITCODE) {exit $LASTEXITCODE}
if ($Mode -eq 'verify') {exit 0}
if ($Mode -ne 'server') {Start-Process -FilePath "$PSScriptRoot\target\release\fuguang-desktop.exe"}
if ($Mode -ne 'desktop') {& "$PSScriptRoot\target\release\fuguang-server.exe"}