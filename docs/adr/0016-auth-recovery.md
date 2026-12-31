# 0016. Renew access tokens after suspend and report authentication failures

**Accepted · 2026-12-26**

## Context

In [issue #3](https://github.com/ocdi/onedrive-fuse/issues/3), a mount
kept serving cached data after a long sleep. Linux monotonic time excluded
the sleep interval, so the client kept sending an expired token. Graph
answered HTTP 401 and the tray reported a reachable service.

## Decision

Measure Graph and SharePoint token age with Linux `CLOCK_BOOTTIME`. Keep
the 90-second renewal margin. On an authenticated 401, retry a cloneable
request once, preserving its body, ranges and preconditions. Under the
session lock, refresh only if the rejected token is still current or its
replacement is due for renewal. Keep the Graph and SharePoint access
tokens separate. Signed transfers use their URL alone.

Report a rejected sign-in, a keyring problem or a temporary refresh failure
through an optional line in `activity.sock`. Track Graph and SharePoint
independently. A successful authenticated request clears the warning for
that resource. A failed keyring write needs a successful save to clear it.
Status reads can proceed during token exchange.

An unattended login can fail before the activity socket exists. Atomically
replace a private `auth-startup` file with just the fixed warning. Ignore
it after 90 seconds, allowing for the service's 30-second retry interval.
Live activity takes precedence. The tray uses one notification ID per
profile and opens **Manage profiles** for user-directed recovery.

Show temporary refresh failures in **Manage profiles** immediately. To allow Wi-Fi
to reconnect after resume, notify only when the same resource fails again
at least 30 seconds of awake time after the first failure without recovery.
For unattended startup, notify on a second temporary failure while the
previous marker is fresh. Sign-in and keyring alerts remain immediate.

## Alternatives and consequences

Wall-clock changes can distort token age. A forced remount after every
wake would disrupt open handles. Retrying all failed writes could repeat
an operation the server already accepted. Transport errors and HTTP 403
therefore never trigger token renewal. Ordinary retry rules still apply.

The tray can miss a failure that resolves between scans. A stopped
service can show its last failure briefly. No credentials, URLs, file
names or raw server responses enter either warning channel.

## Checks and review

Loopback HTTP tests cover expiry, concurrent rejections, conditional writes,
failed refresh and recovery. Desktop tests cover old reports, repeated
alerts, startup expiry and withdrawal. Revisit the startup window if service
retry timing changes, and the replay policy if Microsoft changes how it
signals rejected requests.
