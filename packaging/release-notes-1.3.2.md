# usagio 1.3.2

- Fixed: if Claude or Codex ever stops accepting the client ID usagio refreshes logins with, usagio no longer marks the accounts it refreshes as needing a new sign-in. The logins are kept, and the log says usagio needs an update.
- Changed: usagio identifies itself to Claude with the version of Claude Code installed on your machine instead of a fixed one, so banked limit resets stay available as Anthropic raises the minimum version.
