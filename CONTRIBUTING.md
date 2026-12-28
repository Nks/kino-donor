# Contributing

Thank you for your help. This page is for people. The rules for the code are in [AGENTS.md](AGENTS.md): they are the same for people and for AI agents.

## Before you write code

- **A bug:** open an issue, or send the fix directly if it is small.
- **A new feature, a new setting or a new crate:** open an issue first. A crate, an open port, more data for the hub or more rights for the agent needs a yes from the maintainer.
- **A security problem:** never in an issue. Report it [privately](SECURITY.md).

Three things decide every question, in this order: the security of the machine that the agent runs on, low memory use, and full control for the owner.

## Your pull request

1. Start from `develop`. One pull request changes one thing.
2. A fix comes with a test that fails without it.
3. Run `bash scripts/check.sh all`. It needs only Docker. [AGENTS.md](AGENTS.md#checks) lists the other checks and says when to run them. CI does not run the end-to-end test, so run it yourself if the list says so.
4. Change the documents in the same commit. `CHANGELOG.md` gets a line if a user will notice the change.
5. Write a commit message of one plain sentence that says what changes, such as "End a stuck stream after one write timeout".
6. Say in the description what you did not test. That is normal and helps the review.

You may use AI tools. Read and understand what they wrote before you send it: you answer for it.

## Keep private things private

Everything here is public and stays public.

- No token, no real host name, IP address or local path, and no names from your library. Use `/srv/media` and invented films.
- Your commits keep your name and your e-mail address. GitHub can [hide the address](https://docs.github.com/en/account-and-profile/setting-up-and-managing-your-personal-account-on-github/managing-email-preferences/setting-your-commit-email-address).

## What happens then

The maintainer decides about every pull request and may change something on top of your commits. Your contribution is under the [MIT licence](LICENSE), like the rest of the project.
