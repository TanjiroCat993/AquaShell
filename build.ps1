# Сборка AquaShell. Тулчейн Rust x86_64-pc-windows-gnu; dlltool и as берём из binutils MSYS2 (папка toolchain).
$bin = Join-Path $PSScriptRoot "toolchain\mingw64\bin"
$env:PATH = "$bin;$env:PATH"
$env:CARGO_TERM_COLOR = "never"
Set-Location $PSScriptRoot
cargo build --release @args
