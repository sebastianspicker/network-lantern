# Windows tuning

Windows tuning is optional. Path and throughput diagnostics do not depend on it.
Verify and preview before you consider changing any state.

## Actions

| Action | Behavior | Elevation |
| --- | --- | --- |
| `Verify` | Reads local QoS enablement and requested managed port policies | No |
| `Backup` | Exports supported registry, QoS, NIC, RSC, and power-plan state | Yes, except `-DryRun` |
| `Apply` | Backs up current state, verifies the backup, then applies the selected profile | Yes, except `-DryRun` |
| `Restore` | Validates and restores a prior backup | Yes, except `-DryRun` |

Restore needs elevation even with `-DryRun` when the backup is in the protected
default folder, which only Administrators and SYSTEM can read.

The CLI exits 0 when its structured result reports success and 1 otherwise. Add
`-PassThru` to return the structured result to the pipeline.

## Profiles

| Profile | Apply behavior |
| --- | --- |
| `Safe` | Enables local QoS marking and creates requested UDP port or application DSCP policies |
| `Measured` | Applies `Safe`, disables supported NIC power-saving properties, and selects the High Performance power plan by default |

The profile names describe two comparison sets, not a promise. They do not
guarantee a latency or throughput improvement. See the
[tuning evidence matrix](../evidence/tuning-matrix.md) for the exact included and
excluded settings.

## Preview

Preview `Safe` with one UDP port policy:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Apply -TuningProfile Safe -UdpPorts 5201 -DryRun -PassThru
```

`-DryRun` validates the values needed to build a plan and prints the planned
operations. It does not require elevation and does not write a backup, registry
value, QoS policy, NIC property, or power plan. The format of application paths is
checked here too. Live execution can apply extra validation to hardware-specific
settings, so a successful preview does not prove that Apply will succeed.

A `Measured` preview tries to enumerate active physical adapters. If enumeration
is unavailable, the command can return `Success = True` while reporting
`NicPowerSaving` as `Skipped`. Check `Components`, `Warnings`, and the warning
stream.

## Verify

Check local QoS enablement and the managed policy for UDP port 5201:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Verify -UdpPorts 5201 -PassThru
```

`Verify` requires Windows and `Get-NetQosPolicy`. It reports failure when local
QoS marking is absent, a requested managed port policy is missing, or QoS state
cannot be enumerated. It does not verify NIC or power-plan state.

## Backup and apply

The default backup folder is `%ProgramData%\NetworkLantern`. Use `-BackupFolder`
to choose another trusted path.

On first use, the module validates the existing `%ProgramData%` ancestor for
SYSTEM ownership, safe ACL semantics, and reparse-point takeover. It then creates
the `NetworkLantern` child with an exact Administrators/SYSTEM-only ACL. Custom
folders still require an already trusted private parent.

Back up the supported state:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Backup -BackupFolder 'C:\ProgramData\NetworkLantern' -PassThru
```

Apply `Safe` after reviewing a dry run:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Apply -TuningProfile Safe -UdpPorts 5201 `
  -BackupFolder 'C:\ProgramData\NetworkLantern' -PassThru
```

Apply creates the backup before it changes anything. It refuses to continue if
the backup status, manifest, expected artifacts, digests, or path-trust checks
fail. If the folder already holds a verified backup, Apply keeps it so the
original settings survive repeated runs; only `-Action Backup` replaces it. Adapters without advanced properties or RSC rows (VMs, Wi-Fi) produce an
empty, valid backup for those components; only a read error fails the backup. A
declined confirmation is reported as `Skipped`, not `OK`. Apply and Restore ask
for exactly one confirmation (`ShouldProcess`, high impact) before any change;
internal changes do not prompt per item. `-WhatIf` makes no change. A
non-interactive session cannot answer the prompt, so it must pass `-Confirm:$false`
explicitly to proceed; the workflow orchestrator does not pass it.

Backup folders classified as sensitive system paths are rejected.
`-AllowUnsafeBackupFolder` bypasses that location check only. It does not bypass
elevation, manifest validation, artifact validation, or restore trust checks.

## Application policies

Application DSCP policies require both `-IncludeAppPolicies` and one or more
`-AppPaths` values:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Apply -TuningProfile Safe -IncludeAppPolicies `
  -AppPaths 'C:\Program Files\Example\example.exe' -DryRun -PassThru
```

The orchestrator exposes both CLI parameters. Its JSON workflow profile accepts
`appPaths`, but it has no profile key for `IncludeAppPolicies`; pass the switch
explicitly when you need application policies.

## Restore

Validate a backup without changing state:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Restore -BackupFolder 'C:\ProgramData\NetworkLantern' `
  -DryRun -PassThru
```

Run restore only after inspecting the preview and confirming an independent
recovery method:

```powershell
pwsh -NoProfile -File .\apps\windows-tuning\Invoke-NetworkPathTuning.ps1 `
  -Action Restore -BackupFolder 'C:\ProgramData\NetworkLantern' -PassThru
```

Restore rejects missing, malformed, duplicate-key, incompatible-newer, or
untrusted manifests. It also rejects missing required artifacts, digest
mismatches, reparse-point backup paths, replaced staging directories, and
registry, QoS, NIC, RSC, or power-plan content outside the module's managed
schemas and scope. Approved artifacts are copied to protected staging and checked
again before each restore component.

Restore writes back only the values Apply changes: the `Do not use NLA` value
under the Windows TCP/IP QoS key (deleted again when it was absent at backup
time), managed QoS policies, NIC advanced properties by their backed-up registry
values, RSC state, and the power plan. The SystemProfile and AFD registry
exports are kept for reference but are never imported. The `BackgroundOnly`,
`SchedulingCategory` and `SFIOPriority` entries in the SystemProfile export are
placeholders: they do not match the Windows value names and can show as absent
although the values exist. A backup written before
the QoS-key value was recorded (manifest schema below 4) skips that value with a
warning.

If managed-QoS policy inventory fails, the QoS component returns `Warn` without
creating or removing policies. The public restore result is unsuccessful and the
CLI exits 1; read its warnings before you attempt recovery again.

Digests prove bundle integrity, not authentic provenance. Restore only a locally
created backup kept under trusted access control. An imported or transferred
bundle needs an independent provenance check first.

When you do not pass an explicit backup folder, Restore can fall back to the
previous default backup location if the current default has no manifest and the
previous location does. Current validation still applies. The exact compatibility
path is documented in the
[migration guide](../migration/from-network-diagnostics-suite.md).

The elevated apply and restore cycle has not been completed on a disposable
Windows VM for this revision. The private test suite covers dry runs, backup refusal,
manifest and digest validation, path trust, staging replacement, and scoped
restore behavior.

## Rust CLI and desktop

The Rust implementation uses the same profiles and backup format, but differs in
these points:

- **Restore a backup with the tool that made it.** Files written by the PowerShell tool
  inherit their permissions from the folder, and the Rust tool refuses inherited
  permissions.
- **A failed Apply is undone.** When a step fails, everything changed so far is
  rolled back, where the PowerShell tool continues with `Warn`. A power plan that
  cannot be activated is the exception: it is reported as `Warn`.
- **Apply replaces only policies for the same port or application.** Policies for other
  ports stay until Restore. Application policies are numbered, so a new list can also
  replace those of an earlier one.
- **Apply refuses a backup that lacks what it changes.** Backups from older versions
  can lack the QoS policies or the power plan. Run Restore first, so that the original
  settings are not lost, and then Backup.
- **A component that ends with `Warn` makes the result unsuccessful**, as in the
  PowerShell Restore. The CLI then exits with 1.
- **Restore stops before the first change** when the QoS policies cannot be read.
- **A Restore preview does not open the backup.** Only a live Restore validates it.
- **Verify compares** the port, protocol and DSCP value of each requested port
  policy, and the path and DSCP value of each requested application.
- **A backup folder may hold only the backup.** Another file in it stops an explicit
  Backup, because replacing the folder would delete the file.
- **NIC changes can restart the adapter** and so interrupt remote sessions.

A failed Restore keeps the state from just before it in
`NetworkLantern-quarantine-<id>` next to the backup folder. A failed Apply that could
not be undone completely keeps it in `NetworkLantern-apply-rollback-<id>`. To go back to
such a state, run Restore with `backupFolder` set to that folder.

## Troubleshooting

- `NicAdvanced` or `Rsc` reports `Warn` after Restore: some settings were not restored,
  often because an adapter from the backup is missing, for example on an undocked
  laptop. The warnings name them. Restore still tries all others.

- Run `Verify` on Windows with the NetQosPolicy cmdlets available.
- Use `-DryRun` to check input and plan construction without elevation.
- A successful dry run does not prove that every adapter-specific setting can be
  changed on the target hardware.
- Do not edit a rejected manifest or backup artifact to force a restore. Create a
  new backup, or investigate the reported validation error.
- Use real mutation only on a host with a tested recovery path.
