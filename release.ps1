# Builds the installer and the portable zip on this computer, into dist\.
# Needs Rust, Python, Inno Setup 6, OpenSSL (Git has it) and the key updates are signed with. Nothing is uploaded.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$version = (Select-String Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 is missing.' }
$key = "$env:USERPROFILE\.deadwax\release-key.pem"
if (-not (Test-Path $key)) { throw "The key for signing updates is missing: $key" }
$openssl = @("$env:ProgramFiles\Git\usr\bin\openssl.exe", (Get-Command openssl -ErrorAction SilentlyContinue).Source) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $openssl) { throw 'OpenSSL is missing.' }

# Keeps the paths of this computer out of the program.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$cargo=cargo", "--remap-path-prefix=$PSScriptRoot=deadwax") -join [char]0x1f
# The same for what is written in C; one of those builds under the short form of the path.
$short = (New-Object -ComObject Scripting.FileSystemObject).GetFolder($cargo).ShortPath
$env:CFLAGS = "/d1trimfile:$cargo\ /d1trimfile:$short\"
cargo build --release --locked --target x86_64-pc-windows-msvc --target-dir target\dist
if ($LASTEXITCODE) { throw 'The build failed.' }

$name = "Deadwax-$version-portable"; $files = "$PSScriptRoot\target\dist\$name"
Remove-Item $files -Recurse -Force -ErrorAction SilentlyContinue; New-Item -ItemType Directory $files, dist -Force | Out-Null
Copy-Item target\dist\x86_64-pc-windows-msvc\release\deadwax.exe, LICENSE $files
# Microsoft's runtime, for computers that don't have it. Meant to be passed along like this.
$crt = Get-ChildItem "$env:ProgramFiles\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\*.CRT", "${env:ProgramFiles(x86)}\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\*.CRT" -Directory -ErrorAction SilentlyContinue | Sort-Object { [version]($_.FullName -replace '.*\\MSVC\\([\d.]+)\\.*', '$1') } | Select-Object -Last 1
if (-not $crt) { throw 'The Visual C++ runtime files are missing.' }
foreach ($d in 'msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll') { Copy-Item "$crt\$d" $files }
python installer\licenses.py "$files\THIRD-PARTY.txt"
if ($LASTEXITCODE) { throw 'The licences could not be gathered.' }
Remove-Item "dist\$name.zip" -ErrorAction SilentlyContinue
Compress-Archive $files "dist\$name.zip"
& $iscc /Qp "/DVersion=$version" "/DFiles=$files" installer\deadwax.iss
if ($LASTEXITCODE) { throw 'The installer could not be made.' }
Push-Location dist
# What installed copies look at: the newest version and its installer, signed.
$setup = "Deadwax-$version-setup.exe"
$note = [ordered]@{ version = $version; sha256 = (Get-FileHash $setup).Hash.ToLower(); size = (Get-Item $setup).Length } | ConvertTo-Json -Compress
Set-Content latest.json $note -NoNewline
& $openssl dgst -sha256 -sign $key -out latest.json.sig latest.json
if ($LASTEXITCODE) { throw 'The update could not be signed.' }
& $openssl ec -in $key -pubout -outform DER -out public.der 2>$null
$public = [IO.File]::ReadAllBytes("$PWD\public.der") | Select-Object -Last 65
Remove-Item public.der
if (Compare-Object $public ([IO.File]::ReadAllBytes("$PSScriptRoot\src\release.pub")) -SyncWindow 0) { throw 'This key does not belong to src\release.pub.' }
# The website offers this version.
$site = "$PSScriptRoot\docs\index.html"
Set-Content $site ((Get-Content $site -Raw) -replace 'download/v[\d.]+/Deadwax-[\d.]+-setup', "download/v$version/Deadwax-$version-setup") -NoNewline
Get-ChildItem "Deadwax-$version-*" -Include *.exe, *.zip -Recurse | Get-FileHash | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path $_.Path -Leaf)" } | ForEach-Object { "$_`n" } | Set-Content SHA256SUMS.txt -NoNewline
Get-Content SHA256SUMS.txt; Get-ChildItem | Select-Object Name, Length
Pop-Location
