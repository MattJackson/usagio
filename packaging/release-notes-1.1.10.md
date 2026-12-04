# usagio 1.1.10

- Fixed: renewing a login now shows at once. The account's old error clears and it is refetched straight away, even when it's at its limit; before, a used-up account kept showing `⚠ error` until its reset, as if the renewal hadn't worked.
- Fixed: a Claude sign-in no longer fails with "couldn't read the signed-in account's profile" when the connection drops right after you sign in; usagio asks again before giving up.
