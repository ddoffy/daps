---
name: daps
description: Read, search or change AWS Parameter Store parameters and Secrets Manager secrets with the daps CLI.
---

Global flags go before the subcommand: `daps --region eu-west-1 get /app/key`.

```sh
daps gets /app/prod/ --keys-only    # names under a prefix
daps search TERM --keys-only        # fuzzy search, local cache only
daps -p /app/prod/ refresh          # fill or update that cache
daps get /app/prod/db               # one value, printed raw
printf %s "$V" | daps set /app/prod/db > /dev/null    # set echoes the value
```

- Values are secrets: look up names first, and never repeat a value in chat or logs.
- Ask the user before `set`, `insert`, `secret-set` or `secret-create`. They change AWS.
- Use narrow paths. `/` walks every parameter.
- Never run plain `daps`: it opens an interactive prompt.

For anything else, including secrets, run `daps guide`.
