# Changelog

## Unreleased

Entries that mention Pester, architecture tests, planner tests or files under
`tests/` describe the private test suites.

### Interface redesign ("Lit hop", 2026-12-24)

Replaces "Logbook & Lamp".

- New mark, wordmark and app icons. The mark is a list of rows shaped like a lantern
  with one row lit; the SVG masters are in `docs/brand/`. The desktop icon, the planner
  and the Windows Forms client now share one identity.
- The macOS app bundle has an icon, and the Windows icon contains seven sizes from 16
  to 256 pixels instead of one.
- Reports show path hops, throughput tests and flat legacy records as tables. Missing
  values say so, and the complete JSON stays one click away. The baseline comparison
  has a table as well.
- Content sits on solid rows instead of between rules, labels are in sentence case, and
  only real sequences are numbered. Light and dark themes follow the system setting.
- Amber marks only the Start action and an active run. A plan that changes Windows
  starts in red, a read-only one in neutral ink.
- Planner: workflows are a row of tabs above the form, the command stays in view beside
  it, and phones show every workflow at once. Generated commands are unchanged. The page
  has a preview image for shared links.
- Windows Forms client: new colours and a window icon; the layout is unchanged.
- Desktop DOM: all ids are kept. New are `report-tables`, `report-json`,
  `comparison-summary` and `comparison-json`; `report-rows` and `comparison` now sit
  inside collapsible sections.

### Correctness and reliability fixes (2026-12-23)

Rust CLI and engines:

- Workflow settings: a later layer now always wins, also when the layers spell a key
  differently. `workflow path --target` probes that host instead of the default ones,
  and `--target` follows the selected protocols or trace types instead of forcing
  IPv4.
- Path traces keep the destination row when one early reply arrives, end at a
  destination that only rejects probes, and send their first probes in parallel.
  Traces honour `protocols`. The basic MTU1400_DF round now forbids fragmentation for
  IPv6 as well, or says that the socket cannot. A trace that the destination never
  answered adds a warning.
- DNS: a failing name server no longer counts as "no name", scoped IPv6 name servers
  are used, and AS traces no longer send private hop addresses to Team Cymru.
- Throughput: a UDP test that loses every datagram reports 100 % loss instead of
  none; a full send queue on macOS no longer aborts a test; loss excludes the warm-up
  when the server reports it; a busy or restarting server is retried for two seconds;
  a server that ends the test is reported at once; link-local IPv6 servers work.
- A UDP result says when the server saw much less than was sent, because loss after the
  last datagram it saw is not counted.
- The UDP ramp stops when loss exceeds the threshold, not when it equals it, and
  after a failed step. Legacy UDP rates without a suffix are read as Mbit/s.
- A cancelled measurement counts as skipped instead of succeeded or failed, and a
  measurement counts only once its record is written.
- Live runs print where results are saved and, in a terminal, how far they are. Plan
  warnings are logged. A second Ctrl-C stops at once, and SIGHUP saves the run and
  exits with 129, except under `nohup`.
- As root, a relative output folder is refused. File errors name the file. Results
  can be saved to volumes without full-flush support, such as network shares.
- Reports: an export named `summary.json` keeps its measurements, interrupted runs
  can be shown and exported by their directory, and `runs compare` no longer panics
  on extreme counts.
- Help and usage errors print as plain text unless `--json` is given.
- Path and tuning commands refuse measurement flags they do not use, such as `--port`.
  A missing `--config` file exits with 11, and incomplete output with 1.
- `doctor` recognises a registered helper.

Rust Windows tuning and helper (not yet run on a Windows or Linux host):

- Backup works on hosts with RSC-capable adapters, finds the adapters that are up,
  keeps all values of a NIC property, and reads and writes application paths with
  `&`, `'` or `_x`. Legacy backups with RSC data are accepted.
- Apply changes only policies for the ports and applications in the reviewed plan, and
  refuses a backup that lacks the QoS policies or the power plan. Failed QoS changes are
  undone policy by policy, and messages name what could not be brought back.
- Application policies no longer make later tuning actions fail.
- Restore no longer writes the SystemProfile and AFD values, writes back only the NIC
  settings that Apply changes, and writes NIC, RSC and QoS settings only where they
  differ. A missing power plan is a warning.
- Verify checks what a policy matches, covers requested applications, and reads the
  real state also with `dryRun`.
- The default backup folder below `%ProgramData%` is accepted: parent folders may let
  others create entries, but not delete, change permissions or take ownership. This now
  covers single users, too.
- A component that ends with `Warn` makes the result unsuccessful, so the CLI exits with 1.
- A backup folder with other files in it is refused before it is replaced. An
  interrupted Backup is repaired by the next action, and leftover folders are named.
  Only folders the tool created itself can be deleted.
- Backup folders spelled with a trailing dot or a short name such as `PROGRA~1` are
  checked like their full names.
- Helper: installation on Windows, credential access on Linux and registration after
  approval on macOS no longer fail. Cancelling does not cut a tuning change short, an
  interrupted removal can be repeated or ends after 150 seconds, and other local
  processes can no longer use up the macOS connection slots.
- Helper: each Linux user has a runtime folder of their own, `/run/network-lantern/<uid>`,
  and the Windows pipe has a name only administrators can create. Install the new unit
  file and register again. The Windows installer reports why it failed.

Desktop and planner:

- Quitting from the macOS menu or Dock saves the active run first.
- Saving over an existing profile asks for confirmation. A loaded workflow profile
  applies only while it is in Additional settings.
- The tuning plan shows ports, DSCP, application paths, power plan and backup folder.
  Exports report the full path of the file.
- The planner rejects a test limit below the planned count, accepts only real IPv6
  addresses, including ones with a zone, and names the shells its quoting works in.
- Keyboard focus, accessible names and the activity log were improved.

PowerShell and Bash:

- Windows tuning: Backup can export the registry keys again. A backup with a failed
  component is not published, a failed read leaves the previous backup untouched, and
  Apply refuses a backup without the state it needs. Restore changes only the NIC
  properties Apply changes, and a missing adapter no longer blocks the rest. Apply no
  longer also changes properties such as `AdvancedEEE` when it means `*EEE`. Application
  paths must be absolute local `.exe` paths. A relative `-BackupFolder` works in an
  elevated prompt.
- Throughput: UDP loss and jitter are read from the receiver's figures. Long or
  many-stream tests are no longer cut off at 1 MiB of output. IPv4 runs pass `-4`.
  The window loads all settings of a profile and refuses to save invalid ones.
- Throughput: elevated runs work without a profile. An invalid profile in strict mode
  and an invalid UDP rate exit with 11, and result files that could not be written with
  14. `FailureBreakdown` in the summary is always a list.
- Path: Ping fails without an echo reply, Ctrl+C works while a tool runs, and
  `ping`, `tracert` and `pathping` start from the Windows system folder.
- Comma-separated lists work with `pwsh -File`. Relative output and backup folders
  are resolved against the current PowerShell location. Workflow profile keys with
  the wrong casing warn.
- Bash: works on Bash 4.0 to 4.3 again, rejects multi-line lists, and requires
  `MTR_TIMEOUT_SECONDS` from 1 to 86400.

Gate and dependencies:

- The secret scan finds PKCS#8 and PGP private keys and more API key formats, scans
  files with non-ASCII names, and fails when it cannot list or read files.
- `serde_json`, `url`, `rustix`, `serde` and `pin-project-lite` are updated to
  versions without known advisories, and `quick-xml` to 0.42.
- Every pull request runs the Ubuntu lint and Rust jobs.
- The prerequisite check covers `make` and Node.js 22.12.

### Repository audit fixes (2026-11-01)

- Windows tuning (Rust and PowerShell): Apply keeps an existing verified backup
  instead of replacing it, so a repeated or retried Apply cannot overwrite the
  original settings. Only an explicit Backup replaces it, and an unverifiable
  backup folder refuses Apply.
- Rust Windows tuning: back up and restore "Do not use NLA" (`TcpipQos`); roll back
  from the backup when any Apply step fails, including QoS deletion; read WMI
  sint8/uint8 values (`VT_I2`/`VT_UI1`) so existing DSCP policies no longer fail
  Verify, Apply and Restore; leave NIC properties without a registry value out of
  the backup instead of failing it, and change or restore only backed-up properties
  that differ; validate the backup parent before creating it; release WMI before
  COM is uninitialized.
- QoS ownership: Apply, Backup and stale-policy removal touch only
  `NETWORK_LANTERN_*` and `NDS_QOS_*` policies. Generic legacy names (`QoS_APP_`,
  `QoS_UDP_TS_`, `QoS_UDP_CS2_`) are replaced only by Restore, and only when the
  backup names them.
- `workflow windows-tuning` carries the reviewed operation hash at the top level,
  so `--expect-hash` and the desktop pin apply to it, and Windows refuses it
  without the hash.
- Path basic counts a host as reached only when the destination answered; a router
  answering a trace hop no longer turns a down host into a success.
- `runs export` refuses an existing destination. Run listing orders native runs by
  the modification time of `summary.json` (finish time) instead of parsing every
  summary for each page.
- Helper: the Windows service reads the request length before impersonating the
  pipe client, because Windows refuses impersonation before the first read; the
  Windows and Linux services keep serving after a failed accept. Removed the unused
  privileged `RunDiagnostics` operation and the probe wrappers only it used.
- Desktop: release builds keep the default results, profile and hosts paths in the
  per-user app data directory; closing during a helper registration change waits
  for it; deleting a missing profile says so; a poll error clears after the next
  successful poll.
- Legacy PowerShell and Bash: power-plan backups pass their own validation and
  Restore passes the plan ID the way Apply does; an unreadable run index is backed
  up before a fresh one starts; `--bidir` rows report the reverse direction as Rx;
  the iperf3 output cap grows with streams and duration; `-IpVersion` is enforced
  when the reachability check is skipped; RSC restore failures are reported; a
  `-UdpStep` below 1 Mbps warns; Apply changes only NIC properties the backup
  holds; the MTR runner refuses identical JSON and table log paths.

### Alpha readiness remediation

- Run native path probes and the throughput ICMP preflight without root: ICMP
  sockets fall back to unprivileged datagram sockets (macOS; Linux within
  `net.ipv4.ping_group_range`), and TCP traces on macOS and unprivileged Linux use
  per-probe `connect()` with the hop limit set. `doctor` reports the socket access
  it actually has instead of assuming it.
- Report why a measurement failed in the run summary's `warnings`, count partly
  failed hosts as partial failures, and add `-v`/`--verbose`,
  `NETWORK_LANTERN_LOG` and a per-run `run.log` for bug reports.
- Accept system-owned symlinked ancestors such as macOS `/tmp` and `/var` in
  output and profile paths; user-created links are still refused and named.
- List runs newest first by start time, including interrupted runs; add
  `NETWORK_LANTERN_HOSTS_FILE`, inline `hosts.conf` comments and a warning when
  built-in hosts are used; pin reviewed tuning plans with
  `expected_operation_hash`/`--expect-hash`; refuse tuning on non-Windows hosts
  before a run directory is created.
- Throughput engine: reject port 0, use 1440-byte UDP datagrams over IPv6, skip
  short stray datagrams, report cancellation during retries as cancellation, cap
  pacer catch-up bursts, try every resolved address, and send non-zero payloads.
- Path engines: keep MPLS labels when extensions carry padding or more than 64
  labels, skip the MTU1400 round for TCP traces with a warning, stop runs after
  three cycles in which every probe failed, use the dominant responder as the hop
  address, try every system resolver, and keep PTR failures from failing non-AS
  traces.
- Helper: no panic on a young monotonic clock, distinct errors for a missing
  systemd unit, idempotent removal, and logged connection errors.
- Legacy PowerShell and Bash: per-tool path timeouts and output-based status,
  validated throughput configuration and arguments (exit 11), iperf3 JSON errors
  honoured by retries, partial results kept on interruption, Rust v2 profile
  stores read, a `-Summary` table, and an explained `mtr` permission failure.
  Windows tuning backs up and restores the QoS "Do not use NLA" value (manifest
  schema 4), accepts hosts without NIC/RSC rows, restores only values it changes,
  reports declined actions as skipped, and guards its staging cleanup with an
  allowlist.

### Security fixes

- Require explicit Administrators ownership and exact protected ACLs for Windows
  helper identity and credential state, including validation before startup reads.
- Treat Windows drive-relative and root-relative throughput profile and
  configuration paths as relative for elevated-operation policy.
- Bound RFC 4950 MPLS metadata to 64 labels per response before any path engine
  can retain or aggregate the network-controlled values.

### Interface redesign ("Logbook & Lamp")

- Desktop and planner share one token set and bundled OFL fonts (Atkinson
  Hyperlegible Next and Mono); no font is fetched from a third party. Light and
  dark themes follow the system setting.
- The desktop plan preview now summarizes the Rust plan as a manifest: targets,
  planned tests or items, nominal time, budget, whether Windows settings change,
  helper requirement, and ordered tuning operations. The resolved JSON remains
  available and now starts collapsed. Tauri commands and payloads are unchanged.
- Amber marks only the Start action and an active run; red marks changes and
  removal. A Configure → Review → Run indicator follows the preview state.
- Static copy rewritten; behavioural status strings are unchanged except
  "planned items" pluralization. DOM contract regenerated with all ids kept.

### Repository reconstruction

- Restore regular file modes: only the seven directly invoked shell scripts are
  executable, and the architecture test now rejects any other executable file.
- Give process statuses one home (`contracts::exit`) and derive the run state
  from a status in one place. CLI exit codes are unchanged: CLI tests pin the
  parse and validation statuses, and runtime tests pin interruption.
- Fix: a desktop run that fails before writing a summary now reports status `1`
  for non-throughput capabilities, matching its summary and the CLI, instead of
  the throughput status table.
- Split the Rust runtime's application layer into request, planning, execution,
  errors, workflow, profile, and report modules with no module cycles, and make
  internal modules crate-private; the summary record is a typed struct
  with a golden key test.
- Replace the compressed desktop frontend with focused TypeScript modules. DOM
  structure, command payloads, and screenshots match the previous interface.
- Pin run states and error categories shared by Rust and the desktop in
  `tests/fixtures/contracts/wire-enums.json`.
- Use one ShellCheck list (`make lint`) and one Pester entrypoint
  (`scripts/ci.ps1 -Filter`); remove `scripts/Invoke-Tests.ps1`,
  `scripts/Get-RepoRoot.ps1`, the rename-era identity guard, the retired-path
  test, and the benchmark harnesses that could not run from a clean checkout.
- Check that default path targets agree across all five sources, run the
  architecture tests in Rust CI, and test the planner before Pages deploys it.
- Remove unused Rust dependencies (`chrono` in helper, `thiserror` in path-trace,
  `libc` in runtime).

### Architecture reconstruction

- Add explicit `NetworkLantern.Path` and `NetworkLantern.Workflow` modules and
  reduce their public scripts to parameter and exit-status adapters.
- Make the Bash MTR feature load through one composition root and move CLI
  orchestration out of the public shell entrypoint.
- Split throughput exports into `Public/`, keep implementation in `Private/`,
  and remove runtime dependencies on development scripts and private paths.
- Replace the compact cross-capability test file with capability-owned behavior
  suites and mechanical dependency-boundary checks.
- Preserve supported execution entrypoints, module exports, profile/report
  formats, exit codes, locking, cancellation, and Windows restore compatibility.

### Alpha release preparation

- Define `0.1.0-alpha.1` as the first unified repository release candidate.
- Document the alpha compatibility boundary, platform limits, runtime
  requirements, configuration precedence, local state, and troubleshooting.
- Distinguish normal throughput run previews from explicit profile save and
  delete operations, which modify the selected profile store.
- Align contribution, security, verification, issue, and pull request guidance
  with the current validation commands.

### Public interface rename

- Rename the project to Network Lantern and use `network-lantern` as the
  intended repository slug.
- Rename active operator commands to `Invoke-NetworkLantern.ps1`,
  `Test-NetworkPath.ps1`, `test-network-path.sh`,
  `Measure-NetworkThroughput.ps1`, `Measure-NetworkThroughput-GUI.ps1`, and
  `Invoke-NetworkPathTuning.ps1`.
- Remove the obsolete tuning GUI guidance stub; the tuning CLI is the sole
  supported tuning entrypoint.
- Rename the throughput and Windows tuning modules to
  `NetworkLantern.Throughput` and `NetworkLantern.WindowsTuning`.
- Rename exported tuning helpers to `Get-NetworkLanternDefaultBackupFolder`
  and `Test-NetworkTuningAdministrator`.

### Windows safety and recovery

- Make tuning `-DryRun` non-mutating and non-elevated for Apply, Backup, and
  Restore previews. Real Apply, Backup, and Restore remain elevation-gated.
- Remove the public administrator-check bypass from the tuning command and
  exported function.
- Require a complete, verified backup before Apply reaches any tuning mutation.
- Advance backup manifests to schema 3 with artifact digests, backup path trust
  checks, protected restore staging, and revalidation before restore consumers.
- Isolate Windows restore fixtures with trusted disposable access controls.
- Replace host `netsh` execution in the reset-scope test with a test double that
  verifies the intended calls.

### Verification and portability

- Load exactly PSScriptAnalyzer 1.24.0 and Pester 5.7.1 in local and CI gates.
- Fail full and filtered Pester gates when no tests are selected or executed.
- Replace the Bash test suite's Python JSON dependency with `jq`.
- Normalize text files to LF through `.gitattributes`.
- Add a read-only prerequisite report and document the cross-shell and
  PowerShell-only verification paths.

### Repository hygiene

- Keep mutable throughput profiles in ignored local state instead of a tracked
  JSON store.
- Keep machine-local state, operational output, packet captures, and tuning
  exports outside version control.
- Ignore Python bytecode caches, pytest caches, and TypeScript build metadata.
- Make the local secret scan inspect tracked and non-ignored untracked files.
- Align maintained documentation with `main` as the integration branch and the
  current source layout.

### Portability and presentation

- Replace locale-specific default path targets with globally neutral public
  services (`cloudflare.com`, `google.com`, `wikipedia.org`, `amazon.com`) in the
  Bash, PowerShell, and Rust path defaults and in `config/hosts.conf`.
- Publish the static command planner to GitHub Pages through a dedicated
  workflow.
- Add a static-planner screenshot tour to the README.

### Implementation structure

- Split throughput native-process, invocation, metric, and test-execution
  helpers into responsibility-specific private files with explicit load order.
- Split Windows backup, manifest validation, restore staging, component
  restore, and action orchestration into responsibility-specific private files.
- Split throughput implementation responsibilities behind an explicit module
  load order.

## Pre-alpha development snapshot (2026-04-18)

This snapshot was previously labeled `v1.0.0`, but no matching Git tag exists
locally or remotely. It is kept as development history, not a published stable
release.

### Added

- Added isolated child-process orchestration with serialized array arguments.
- Added direct regression tests for Triage, Path, and Baseline workflows.
- Added per-stage path status fields and a derived overall status for each
  result row.
- Added failed-stage reporting and made path process status reflect any planned
  stage failure.
- Distinguished skipped pathping work from successful pathping work.
- Removed ambient caller-scope dependencies from path round and diagnostic
  helpers.
- Changed the Bash default to the bounded
  `ICMP4,ICMP6,TCP4,TCP6` by `Standard` matrix.
- Rejected empty Bash type, round, and host selections.
- Added structured throughput CLI exit handling for initialization failures.
- Moved throughput defaults into the module and kept CLI forwarding limited to
  explicitly supplied or configured values.
- Replaced permissive IPv6 validation with `IPAddress.TryParse` and rejected
  scope identifiers.
- Made Windows tuning verification report unavailable QoS enumeration as an
  unknown component and a failed verification.
- Added Windows backup schema validation, metadata, and scope-bounded reset
  behavior.

### Changed

- Removed legacy Windows tuning helpers from the exported module surface.
- Changed the legacy tuning GUI entrypoint from an error to an informational
  CLI redirect.
- Narrowed `Compare-Iperf3Runs` documentation to the fields it compares.
- Corrected path and QoS error messages.

### Source consolidation

- Consolidated code from the prior Network Diagnostics Suite, MTR path,
  `iperf3` throughput, and Windows UDP jitter workspaces.
- Replaced the earlier Windows tuning surface with an optional CLI workflow.
- Added umbrella orchestration, workflow documentation, migration notes, and a
  unified CI configuration.
