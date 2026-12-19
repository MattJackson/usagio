# usagio 1.3.0

- Changed: one answer to "is this account usable?", shared by auto-swap and every part of the menu. An account with too little room left to be worth switching to (for example Antigravity at 99.97%) shows as locked with a countdown to its reset, in its row and in the menu bar, instead of a percentage that looks available.
- Changed: the menu bar title no longer says "Switch". When the account you're on is used up it shows that account's own countdown; moving to an account with room is auto-swap's job.
- Changed: auto-swap switches just before an account runs out, judged by how fast it is being used, instead of at a fixed 99%. Claude and Codex accounts at 99% still have room and are only locked at 100%.
- Fixed: if you pick an account that is used up (or nearly), usagio keeps you on it until it resets instead of switching you away a couple of minutes later.
- Fixed: auto-swap no longer moves you to an account with only a sliver of room left, which it would then have to leave again at once.
