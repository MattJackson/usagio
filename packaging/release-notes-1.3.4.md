# usagio 1.3.4

- Fixed: an Antigravity account could show too much usage (43% of the week used while Google and `agy` said 33%), because usagio ignored a reading lower than the last one until the reset. It now always shows what Google reports: used is 100% minus the remaining share.
