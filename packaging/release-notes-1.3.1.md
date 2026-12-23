# usagio 1.3.1

- Fixed: an Antigravity account signed in with agy 1.6 showed as "no subscription", and auto-swap moved off it, although it had a plan and room left. Its usage shows again. If Google ever turns down usagio's request in this way again, the account keeps its last reading and plan instead of being called unsubscribed.
- Fixed: when Google's quota service doesn't answer, usagio asks again after 4 seconds (up to four times) instead of waiting 15 seconds and giving up until the next check.
- Changed: refreshing an Antigravity login also tries the sign-in clients found in the installed `agy`, and reads them again when agy updates itself, so a new agy version is less likely to break it.
