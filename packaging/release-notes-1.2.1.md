# usagio 1.2.1

- Changed: auto-swap uses every account to the end. It switches at 99% (the first reading that counts as used up) instead of a chosen threshold, so no usage is left behind. Settings ▸ Auto-swap is now just Off / On; a threshold saved by an older version is ignored.
- Fixed: auto-swap could pass over the account whose weekly usage resets soonest when its last reading was taken before you switched away from it. It now reads that account and moves to it, so the usage that expires first is used first.
- Added: each auto-swap decision in the decisions log lists every candidate in rank order, with its tier and the checks behind it.
