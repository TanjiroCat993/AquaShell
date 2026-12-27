[CmdletBinding()]
param(
  [Parameter()][ValidatePattern('^\d+\.\d+\.\d+(\.\d+)?$')][string]$Version = '0.9.4',
  [Parameter()][string]$AppExe,
  [Parameter()][string]$AgentDoc,
  [Parameter()][ValidatePattern('^[0-9A-Fa-f]{64}$')][string]$ExpectedAppSha256,
  [Parameter()][switch]$Qa,
  [Parameter()][switch]$CompileQaOnly
)
$ErrorActionPreference='Stop'
$Root=$PSScriptRoot
if($CompileQaOnly -and !$Qa){throw '-CompileQaOnly requires -Qa; production builds are unchanged.'}
$Csc=Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if(-not (Test-Path -LiteralPath $Csc)){throw 'Missing Windows .NET Framework 4 compiler.'}
$Output=Join-Path $Root $(if($Qa){'out-qa'}else{'dist-'+$Version})
if(Test-Path -LiteralPath $Output){throw "Output already exists: $Output. Rename it before rebuilding."}
New-Item -ItemType Directory -Path $Output | Out-Null
$Payload=Join-Path $Output 'payload'
New-Item -ItemType Directory -Path $Payload | Out-Null
$Release=Join-Path $Output 'ReleaseInfo.cs'
$Info=Join-Path $Output 'AssemblyInfo.cs'
function Write-Info([string]$Title, [string[]]$Hashes){
    $Quoted = ($Hashes | ForEach-Object {'"'+$_+'"'}) -join ','
    [IO.File]::WriteAllText($Release,('namespace AquaInstaller { internal static class ReleaseInfo { public const string Version = "'+$Version+'"; public static readonly string[] Hashes = { '+$Quoted+' }; } }'),[Text.UTF8Encoding]::new($false))
    $four = if($Version.Split('.').Count -eq 3){$Version+'.0'}else{$Version}
    [IO.File]::WriteAllText($Info,("using System.Reflection;"+[Environment]::NewLine+'[assembly: AssemblyTitle("'+$Title+'")]' + [Environment]::NewLine+'[assembly: AssemblyDescription("AquaShell - Windows personalization")]'+[Environment]::NewLine+'[assembly: AssemblyProduct("AquaShell")]'+[Environment]::NewLine+'[assembly: AssemblyCompany("TanjiroCat")]'+[Environment]::NewLine+'[assembly: AssemblyVersion("'+$four+'")]'+[Environment]::NewLine+'[assembly: AssemblyFileVersion("'+$four+'")]'+[Environment]::NewLine+'[assembly: AssemblyInformationalVersion("'+$Version+'")]'),[Text.UTF8Encoding]::new($false))
}
function Compile([string]$Destination,[string]$Title,[string[]]$Hashes,[string[]]$Defines,[string[]]$Resources){
    Write-Info $Title $Hashes
    $args=@('/nologo','/target:winexe','/platform:x64','/optimize+','/debug-','/codepage:65001',('/out:'+$Destination),('/win32manifest:'+(Join-Path $Root 'app.manifest')),('/win32icon:'+(Join-Path $Root 'AquaShell.ico')),'/reference:System.dll','/reference:System.Core.dll','/reference:System.Drawing.dll','/reference:System.Windows.Forms.dll',('/resource:'+(Join-Path $Root 'AquaShell.png')+',Brand.Art'),('/resource:'+(Join-Path $Root 'AquaShell.ico')+',Brand.Icon'))
    if($Defines.Count -gt 0){$args+=('/define:'+($Defines -join ','))}
    $args+= $Resources
    $args+= @((Join-Path $Root 'Core.cs'),(Join-Path $Root 'Wizard.cs'),(Join-Path $Root 'SelfTest.cs'),$Info,$Release)
    & $Csc @args
    if($LASTEXITCODE -ne 0){throw "Compiler failed ($Title): $LASTEXITCODE"}
}
Copy-Item -LiteralPath (Join-Path $Root 'README-install.md') -Destination (Join-Path $Payload 'README.md')
Copy-Item -LiteralPath (Join-Path $Root 'AquaShell.ico') -Destination (Join-Path $Payload 'AquaShell.ico')
if($Qa){
    [IO.File]::WriteAllText((Join-Path $Payload 'AGENT_STATUS.md'),'QA placeholder only.')
    $fakeSource=Join-Path $Output 'TestPayload.cs'
    [IO.File]::WriteAllText($fakeSource,'internal static class Fake { static int Main(string[] args) { return 0; } }',[Text.UTF8Encoding]::new($false))
    & $Csc '/nologo' '/target:winexe' '/platform:x64' ('/out:'+(Join-Path $Payload 'aqua_shell.exe')) $fakeSource
    if($LASTEXITCODE -ne 0){throw 'QA helper build failed'}
}else{
    if([string]::IsNullOrWhiteSpace($AppExe) -or [string]::IsNullOrWhiteSpace($ExpectedAppSha256)){throw 'Production build requires explicit app executable and expected SHA-256.'}
    $Source=(Resolve-Path -LiteralPath $AppExe).Path
    if((Get-FileHash -LiteralPath $Source -Algorithm SHA256).Hash -ne $ExpectedAppSha256){throw 'Unexpected application SHA-256.'}
    if([string]::IsNullOrWhiteSpace($AgentDoc)){throw 'Production build requires AGENT_STATUS.md from final merged source.'}
    $Doc=(Resolve-Path -LiteralPath $AgentDoc).Path; if([IO.Path]::GetFileName($Doc) -ne 'AGENT_STATUS.md'){throw 'Unexpected agent status documentation.'}
    Copy-Item -LiteralPath $Doc -Destination (Join-Path $Payload 'AGENT_STATUS.md')
    if(-not [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($Source)).Contains('--installer-probe')){throw 'Verified installer contract string not found.'}
    $psi=[Diagnostics.ProcessStartInfo]::new($Source,'--installer-probe'); $psi.UseShellExecute=$false; $psi.CreateNoWindow=$true
    $probe=[Diagnostics.Process]::Start($psi); if(-not $probe.WaitForExit(10000)){throw 'Installer contract probe failed to exit in time.'}
    if($probe.ExitCode -ne 73){throw "Unexpected installer contract probe exit code: $($probe.ExitCode)"}; $probe.Dispose()
    if((Get-FileHash -LiteralPath $Source -Algorithm SHA256).Hash -ne $ExpectedAppSha256){throw 'Application changed during probe.'}
    Copy-Item -LiteralPath $Source -Destination (Join-Path $Payload 'aqua_shell.exe')
    if((Get-FileHash -LiteralPath (Join-Path $Payload 'aqua_shell.exe') -Algorithm SHA256).Hash -ne $ExpectedAppSha256){throw 'Application copy hash differs.'}
}
$Uninstaller=Join-Path $Payload 'uninstall.exe'
$flags=@('UNINSTALLER'); if($Qa){$flags+='QA'}
Compile $Uninstaller 'AquaShell — удаление' @() $flags @()
$names=@('aqua_shell.exe','uninstall.exe','README.md','AquaShell.ico','AGENT_STATUS.md')
$Hashes=@($names | ForEach-Object {(Get-FileHash -LiteralPath (Join-Path $Payload $_) -Algorithm SHA256).Hash})
$resourceArgs=@($names | ForEach-Object {'/resource:'+(Join-Path $Payload $_)+',Payload.'+$_})
$Setup=Join-Path $Output ('AquaShell-Setup-'+$Version+'.exe')
$flags=@(); if($Qa){$flags+='QA'}
Compile $Setup 'AquaShell — установка' $Hashes $flags $resourceArgs
if($Qa -and !$CompileQaOnly){
    $verify=Start-Process -FilePath $Setup -ArgumentList '--verify-package' -WindowStyle Hidden -Wait -PassThru
    if($verify.ExitCode -ne 0){throw 'Package resource verification failed.'}
}
if($Qa -and !$CompileQaOnly){
    $test=Start-Process -FilePath $Setup -ArgumentList @('--self-test',('"'+$Output+'"')) -WindowStyle Hidden -Wait -PassThru
    Get-Content -LiteralPath (Join-Path $Output 'self-test.txt') -Encoding UTF8
    if($test.ExitCode -ne 0){throw "QA failed: $($test.ExitCode)"}
    $preview=Start-Process -FilePath $Setup -ArgumentList @('--preview',('"'+$Output+'"')) -WindowStyle Hidden -Wait -PassThru
    if($preview.ExitCode -ne 0){throw "Preview failed: $($preview.ExitCode)"}
}elseif(!$Qa){
    $sha=(Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $Output 'SHA256SUMS.txt'),($sha+'  '+[IO.Path]::GetFileName($Setup)+[Environment]::NewLine),[Text.UTF8Encoding]::new($false))
}
Get-ChildItem -LiteralPath $Output -File | Select Name,Length
Get-FileHash -LiteralPath $Setup,$Uninstaller -Algorithm SHA256 | Format-List Hash,Path
