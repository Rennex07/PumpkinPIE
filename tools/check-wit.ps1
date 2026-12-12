# Check the v0.2 WIT in the exact SDK checkout resolved by Cargo.
$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($env:WIT_TREE)) {
    throw "WIT_TREE is not set"
}

$metadataJson = cargo metadata --locked --offline --format-version 1
if ($LASTEXITCODE -ne 0) { throw "Could not resolve the locked SDK" }
$sdk = ($metadataJson | ConvertFrom-Json).packages |
    Where-Object { $_.name -eq "pumpkin-plugin-api" }
if (@($sdk).Count -ne 1 -or $sdk.source -notmatch "^git\+https://github\.com/Pumpkin-MC/Pumpkin\?rev=[a-f0-9]{40}#[a-f0-9]{40}$") {
    throw "Expected a single Pumpkin SDK pinned to a Git commit"
}

$sdkDir = Split-Path -Parent $sdk.manifest_path
$tree = git -C $sdkDir rev-parse "HEAD:crates/pumpkin-plugin-wit/v0.2"
if ($LASTEXITCODE -ne 0 -or $tree -ne $env:WIT_TREE) {
    throw "SDK WIT tree $tree does not match $env:WIT_TREE"
}
"SDK WIT tree: $tree"
