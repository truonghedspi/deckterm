param(
  [string]$Version = "",
  [string]$Exe = "target/release/deckterm.exe",
  [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not $Version) {
  $Version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
}
$Version = $Version.TrimStart("v")
$pkgName = "deckterm-v$Version-windows-x64-portable"
$stage = Join-Path $OutDir $pkgName
$zip = Join-Path $OutDir "$pkgName.zip"
$utf8 = New-Object System.Text.UTF8Encoding($false)

New-Item -ItemType Directory -Force -Path $stage | Out-Null
Remove-Item -Force (Join-Path $stage "*") -ErrorAction SilentlyContinue
Copy-Item $Exe (Join-Path $stage "deckterm.exe") -Force
Copy-Item "README.md", "DESIGN.md", "config.example.toml" $stage -Force
[System.IO.File]::WriteAllText((Join-Path $stage "portable.txt"), "deckterm portable mode: configuration and data files live beside this executable (deckterm.toml).`r`n", $utf8)
$seed = @'
# deckterm portable configuration
[[profiles]]
name = "powershell"
host = "local"
local = true
shell = "powershell"

[[profiles]]
name = "cmd"
host = "local"
local = true
shell = "cmd"
'@
[System.IO.File]::WriteAllText((Join-Path $stage "deckterm.toml"), $seed.Replace("`r`n", "`n"), $utf8)

Remove-Item -Force $zip -ErrorAction SilentlyContinue
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
  (Resolve-Path $stage).Path,
  [System.IO.Path]::GetFullPath($zip),
  [System.IO.Compression.CompressionLevel]::Optimal,
  $false
)

$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
[System.IO.File]::WriteAllText("$zip.sha256", "$hash  $(Split-Path -Leaf $zip)`n", [System.Text.Encoding]::ASCII)
Write-Output $zip
Write-Output "$zip.sha256"
