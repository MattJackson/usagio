# usagio 1.1.11

- Fixed: a renew that fails now stays on the account's row (`⚠ renew failed`, with the reason in its menu) until a sign-in succeeds, instead of only flashing a notification while the row kept asking for a renewal as if nothing had happened.
- Fixed: `usagio renew` in a terminal now shows in the running menu-bar app at once, like a renew from the menu: the account's old error clears and it's refetched even when it's at its limit.
