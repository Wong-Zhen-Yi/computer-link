//! Sharing through Windows Internet Connection Sharing (ICS).
//!
//! Reading the state needs no administrator rights: ICS gives the shared
//! (private) port the static scope address, 192.168.137.1 unless changed, so a
//! port counts as shared when its saved TCP/IP settings hold that address.
//! Changing it goes through the `HNetCfg.HNetShare` COM object in an elevated
//! PowerShell, so Windows asks for permission on every change.

use std::os::windows::process::CommandExt;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::Port;
use crate::config::encoded_command;

pub(super) const NOTE: Option<&str> = Some(
    "Windows asks for administrator permission for each change. It shares the connection this computer uses for the internet now, such as Wi-Fi, with one Ethernet port at a time, and gives that port the address 192.168.137.1.",
);
pub(super) const NO_PORTS: &str = "No Ethernet ports found.";

/// Lists physical Ethernet ports, one per line:
/// GUID, shared, link up, carries this computer's internet connection (the
/// lowest-metric IPv4 default route that isn't a VPN), ICS running, name.
const LIST: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$scope = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters' -ErrorAction SilentlyContinue).ScopeAddress
if (-not $scope) { $scope = '192.168.137.1' }
$running = [int]((Get-Service SharedAccess).Status -eq 'Running')
$uplink = Get-NetRoute -AddressFamily IPv4 -DestinationPrefix 0.0.0.0/0 -ErrorAction SilentlyContinue |
    Where-Object {
        $a = Get-NetAdapter -InterfaceIndex $_.ifIndex -ErrorAction SilentlyContinue
        $a -and $a.InterfaceDescription -notmatch 'Tailscale|WireGuard'
    } |
    Sort-Object { $_.RouteMetric + (Get-NetIPInterface -InterfaceIndex $_.ifIndex -AddressFamily IPv4).InterfaceMetric } |
    Select-Object -First 1
foreach ($a in @(Get-NetAdapter -Physical | Where-Object { $_.PhysicalMediaType -eq '802.3' })) {
    $t = Get-ItemProperty ('HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\' + $a.InterfaceGuid) -ErrorAction SilentlyContinue
    $shared = [int]($null -ne $t -and $t.EnableDHCP -eq 0 -and @($t.IPAddress) -contains $scope)
    $up = [int]($a.Status -eq 'Up')
    $gateway = [int]($null -ne $uplink -and $uplink.ifIndex -eq $a.ifIndex)
    "$($a.InterfaceGuid)`t$shared`t$up`t$gateway`t$running`t$($a.Name)"
}
"#;

/// Runs elevated, after `$port`, `$enable` and `$result` are set. ICS shares
/// one public connection with one private one, so turning sharing on replaces
/// whatever was shared before.
const CHANGE: &str = r#"
$ErrorActionPreference = 'Stop'
try {
    $uplink = $null
    if ($enable) {
        $route = Get-NetRoute -AddressFamily IPv4 -DestinationPrefix 0.0.0.0/0 -ErrorAction SilentlyContinue |
            Where-Object {
                $a = Get-NetAdapter -InterfaceIndex $_.ifIndex -ErrorAction SilentlyContinue
                $a -and $a.InterfaceGuid -ne $port -and $a.InterfaceDescription -notmatch 'Tailscale|WireGuard'
            } |
            Sort-Object { $_.RouteMetric + (Get-NetIPInterface -InterfaceIndex $_.ifIndex -AddressFamily IPv4).InterfaceMetric } |
            Select-Object -First 1
        if (-not $route) { throw 'This computer has no internet connection to share.' }
        $uplink = (Get-NetAdapter -InterfaceIndex $route.ifIndex).InterfaceGuid
    }
    $m = New-Object -ComObject HNetCfg.HNetShare
    if (-not $m.SharingInstalled) { throw 'Internet Connection Sharing is not available on this computer.' }
    $private = $null
    $public = $null
    $was = $false
    $configs = @()
    foreach ($c in @($m.EnumEveryConnection)) {
        $props = $m.NetConnectionProps.Invoke($c)
        $config = $m.INetSharingConfigurationForINetConnection.Invoke($c)
        $configs += $config
        if ($props.Guid -eq $port) {
            $private = $config
            $was = $config.SharingEnabled -and $config.SharingConnectionType -eq 1
        } elseif ($uplink -and $props.Guid -eq $uplink) {
            $public = $config
        }
    }
    if ($enable) {
        if (-not $private) { throw 'Windows does not list this Ethernet port for sharing.' }
        if (-not $public) { throw 'Windows cannot share this computer''s internet connection.' }
        foreach ($config in $configs) { if ($config.SharingEnabled) { $config.DisableSharing() } }
        $public.EnableSharing(0)
        $private.EnableSharing(1)
        # Keep sharing on after a restart.
        $key = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\SharedAccess'
        if (-not (Test-Path $key)) { New-Item -Path $key | Out-Null }
        New-ItemProperty -Path $key -Name EnableRebootPersistConnection -PropertyType DWord -Value 1 -Force | Out-Null
        Set-Service SharedAccess -StartupType Automatic
    } else {
        if ($was) {
            foreach ($config in $configs) { if ($config.SharingEnabled) { $config.DisableSharing() } }
        }
        # Return the port to automatic addressing if ICS left its static address behind.
        $a = Get-NetAdapter | Where-Object { $_.InterfaceGuid -eq $port }
        if ($a) {
            $scope = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters' -ErrorAction SilentlyContinue).ScopeAddress
            if (-not $scope) { $scope = '192.168.137.1' }
            $t = Get-ItemProperty ('HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\' + $port) -ErrorAction SilentlyContinue
            if ($t -and $t.EnableDHCP -eq 0 -and @($t.IPAddress) -contains $scope) {
                Remove-NetIPAddress -InterfaceIndex $a.ifIndex -IPAddress $scope -Confirm:$false -ErrorAction SilentlyContinue
                Set-NetIPInterface -InterfaceIndex $a.ifIndex -AddressFamily IPv4 -Dhcp Enabled
            }
        }
    }
    exit 0
} catch {
    Set-Content -LiteralPath $result -Value $_.Exception.Message -Encoding UTF8
    exit 1
}
"#;

struct Adapter {
    guid: String,
    name: String,
    shared: bool,
    up: bool,
    gateway: bool,
    running: bool,
}

fn powershell(script: &str) -> Command {
    let mut command = Command::new("powershell");
    command
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
        .arg(encoded_command(script))
        .creation_flags(crate::CREATE_NO_WINDOW);
    command
}

fn adapters() -> Result<Vec<Adapter>> {
    let output = powershell(LIST)
        .output()
        .context("Could not run PowerShell to read the Ethernet ports")?;
    ensure!(
        output.status.success(),
        "Could not read the Ethernet ports: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let mut adapters: Vec<_> = text.lines().filter_map(parse).collect();
    adapters.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(adapters)
}

fn parse(line: &str) -> Option<Adapter> {
    let mut fields = line.trim_end_matches('\r').splitn(6, '\t');
    let guid = fields.next()?.to_owned();
    let mut flag = || fields.next().map(|field| field == "1");
    let (shared, up, gateway, running) = (flag()?, flag()?, flag()?, flag()?);
    let name = fields.next()?.to_owned();
    Some(Adapter {
        guid,
        name,
        shared,
        up,
        gateway,
        running,
    })
}

pub(super) fn warning(_shared: &[&str]) -> Option<String> {
    None
}

pub(super) fn ports() -> Result<Vec<Port>> {
    Ok(adapters()?
        .into_iter()
        .map(|adapter| Port {
            active: adapter.shared && adapter.up && adapter.running,
            shared: adapter.shared,
            name: adapter.name,
        })
        .collect())
}

pub(super) fn set_sharing(name: &str, enabled: bool) -> Result<()> {
    // Re-read before changing anything, so a stale dialog cannot apply an old state.
    let adapter = adapters()?
        .into_iter()
        .find(|adapter| adapter.name == name)
        .context("Ethernet port is no longer available")?;
    if adapter.shared == enabled {
        return Ok(());
    }
    if enabled && adapter.gateway {
        bail!(
            "{name} is this computer's internet connection. Use a dedicated Ethernet port for sharing."
        );
    }
    ensure!(
        adapter
            .guid
            .chars()
            .all(|c| c.is_ascii_hexdigit() || "{}-".contains(c)),
        "Unexpected adapter ID for {name}"
    );
    let dir = tempfile::tempdir().context("Could not create a temporary folder")?;
    let result = dir.path().join("result.txt");
    let inner = format!(
        "$port = '{}'\n$enable = ${}\n$result = '{}'\n{CHANGE}",
        adapter.guid,
        enabled,
        result.display().to_string().replace('\'', "''"),
    );
    let outer = format!(
        "$p = Start-Process -FilePath powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', '{}'; exit $p.ExitCode",
        encoded_command(&inner)
    );
    let output = powershell(&outer)
        .output()
        .context("Could not run PowerShell to change internet sharing")?;
    if output.status.success() {
        return Ok(());
    }
    if let Ok(message) = std::fs::read_to_string(&result) {
        let message = message.trim_start_matches('\u{feff}').trim();
        if !message.is_empty() {
            bail!("{message}");
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("canceled by the user") || stderr.contains("cancelled by the user") {
        bail!("Sharing was not changed because Windows did not get administrator permission.");
    }
    bail!("Could not change internet sharing: {}", stderr.trim());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adapter_lines() {
        let adapter = parse("{AD54CF63-B4A6}\t1\t0\t0\t1\tEthernet 2\r").unwrap();
        assert_eq!(adapter.guid, "{AD54CF63-B4A6}");
        assert_eq!(adapter.name, "Ethernet 2");
        assert!(adapter.shared && !adapter.up && !adapter.gateway && adapter.running);
        assert!(parse("{AD54CF63-B4A6}\t1\t0").is_none());
    }
}
