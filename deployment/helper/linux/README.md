# Linux helper deployment

Install the release-built `network-lantern-helper` as the root-owned, non-writable
file `/usr/libexec/network-lantern-helper`. Install the template unit in
`/usr/lib/systemd/system/` and the JavaScript rule in
`/usr/share/polkit-1/rules.d/`, then run `systemctl daemon-reload`.

The desktop and CLI request `network-lantern-helper@<uid>.service` through the
systemd D-Bus API with interactive polkit authorization. For an active local
session, the rule asks for an administrator password each time a numerically scoped
Network Lantern unit is started or stopped. Other sessions, and all other units,
keep systemd's own rules. JavaScript rules need polkit 0.106 or newer; Ubuntu 22.04
has 0.105 and ignores the file.

Registration starts the unit but does not enable it, so after a restart register
again, or run `systemctl enable network-lantern-helper@<uid>` once.

The root service creates one mode-0600 Unix socket for the requested UID in
`/run/network-lantern/<uid>`, plus a mode-0600, caller-owned 32-byte credential under
`/var/lib/network-lantern/clients`. That directory is open to all users on purpose
(mode 0755), so that each can reach their own key. Each actual service start holds its per-UID
instance lock before atomically replacing any credential from an older
incarnation.

Normal and failed shutdowns revoke the credential. As a process-failure fallback,
the unit's `ExecStopPost` invokes the helper's fixed cleanup mode. Cleanup takes
no path or UID argument; it reads the UID from the service environment, validates
the protected parent directories, and acquires the per-UID instance lock before
removing the exact credential. A denied stop or a failed duplicate start
therefore leaves the running service and its credential intact.

The Linux authorization boundary is the approved Unix account: processes under
that UID can read its credential and use its socket. It does not assert a
code-signing identity for the calling application.

Before dispatch, the service validates root-owned ancestors, peer credentials,
request bounds, reviewed-operation hashes, timestamps, and replay nonces. One
operation runs at a time; removal reserves the operation slot and fails while a
mutation or recovery operation is active. Client disconnect and service shutdown
cancel in-flight diagnostics.

These files are deployment inputs only. Repository tests do not install the unit,
invoke polkit, elevate, or run live probes. Operational acceptance needs a
matching-host package install plus tests for authorization denial, wrong UID,
framing limits, disconnect cancellation, service shutdown, and safe removal.
