# Packs the release exe into an installer and an update package.
# Needs vpk: dotnet tool install -g vpk --version 1.2.0
param([Parameter(Mandatory)][string]$Version, [string]$Output = "target/releases")
$ErrorActionPreference = "Stop"

# Everything in the folder is packed, so it holds only the exe.
$folder = "target/pack"
Remove-Item $folder -Recurse -ErrorAction Ignore
New-Item $folder -ItemType Directory | Out-Null
Copy-Item target/release/swiftbox.exe $folder

# The id is also the name of the installation folder in %LOCALAPPDATA%, which updates replace and
# the uninstaller deletes. It must never be "swiftbox": that folder holds the mail data.
vpk pack --packId jonasbo.swiftbox --packVersion $Version --packDir $folder --mainExe swiftbox.exe `
    --packTitle swiftbox --packAuthors jonasbo --icon assets/swiftbox.ico --aumid jonasbo.swiftbox `
    --framework webview2 --shortcuts StartMenuRoot --noPortable --outputDir $Output
if ($LASTEXITCODE) { exit $LASTEXITCODE }
