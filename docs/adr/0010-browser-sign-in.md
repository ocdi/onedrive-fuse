# 0010. Offer desktop browser sign-in with PKCE and a temporary loopback callback

**Accepted · 2026-12-24**

## Context

Device codes work from a terminal and across devices. The desktop can
also let the browser return directly to the wizard. This requires an
[additional redirect URI](../setup.md#optional-browser-sign-in) that
existing app registrations may lack.

## Decision

**Update for [#24](https://github.com/ocdi/onedrive-fuse/issues/24):**
Use browser sign-in by default for new desktop profiles using the project
registration. Keep device codes available in Advanced settings and as the
default for custom registrations and terminal sign-in. Verify personal and
work consent with the project registration before release.

Original decision:

Keep device codes as the default. For interactive desktop setup only,
offer a fresh authorization-code sign-in with S256 PKCE. Keep Microsoft's
tenant, application ID, delegated scopes and cache binding checks unchanged.
Refresh tokens use the same keyring policy after **Finish**.

The setup helper generates a new state and verifier for each attempt.
It binds IPv4 loopback on an OS-assigned port before asking GTK to open
the system browser. [Microsoft matches localhost independently of the port](https://learn.microsoft.com/en-us/entra/identity-platform/reply-url#localhost-exceptions).
Accept a single GET callback at `/` with the expected Host and state.
Reject duplicate parameters and unrelated requests. Limit request size,
connection time and the overall wait. Close the listener before exchanging
the code over HTTPS. Keep the verifier, callback and tokens out of GTK,
logs and browser response text. Cancelling the wizard stops the helper.

## Alternatives and consequences

A fixed port can be busy. An embedded web view would introduce a new
browser dependency and separate the login from the user's normal browser.
The loopback option requires the browser to reach the helper on the same
computer. Device codes remain available for remote sessions.

Test the code exchange, rejected callbacks, timeout, cancellation and
profile preservation locally. Verify personal and work consent with real
registrations before changing defaults. Revisit if Microsoft changes the
desktop redirect rules or supported sign-in methods.
