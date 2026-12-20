# Updates and offline use

Rootbeer keeps the versions it installed so your tools don't change unexpectedly.
`rb use` records them in your user profile's generations; Lua configurations save
them in `rootbeer.lock` alongside `init.lua`. `rb run` records nothing and uses
the index's current default each time.

## Update packages

```sh
rb update neovim
rb update neovim ripgrep
rb update
```

`rb update` moves the packages you name, or every package with no names, to what
the index has now, and leaves the rest where they are. It finds each package
wherever it's installed:

- A package your Lua configuration declares moves in `rootbeer.lock`, and the
  configuration applies. Review and commit the lock alongside `init.lua`.
- A package you installed with `rb use` moves in your user profile.
- A package in both moves in both. Naming a package in neither is an error.

When none of the named packages are in your configuration, it isn't applied.
Pass `--profile` if your configuration's profile strategy reads one from the
command line.

Leave the version out of a declaration to follow the index's default for your
platform, usually the newest release, and run `rb update` when you want it. An
exact request such as `jq@1.8.2` pins that version, though it can move to a
rebuild of the same version. A release line such as `node@24` or a range such as
`jq@^1.7` moves to the newest release it allows. Packages built from a local
checkout are left alone unless you name them.

## Apply a Lua configuration

| Command | Versions and lockfile | Package network access |
| --- | --- | --- |
| `rb apply` | Keep locked entries that still answer their declarations; resolve new or changed ones. | Allowed when needed. |
| `rb apply --locked` | Require a matching lock; never write it. | Allowed to fetch locked outputs. |
| `rb apply --offline` | Resolve nothing new; fail if a locked output isn't in the store. | None. |
| `rb apply --locked --offline` | Require a matching lock and every locked output in the store. | None. |
| `rb update [names]` | Resolve the named declarations, or every one, again, respecting explicit version pins. | Allowed. |

`--locked` and `--offline` are independent.
Adding a package during plain apply does not upgrade unrelated packages. Removing
packages updates the lock, including when the final package is removed.

A lock from an older `rb` is replaced on the next apply without `--locked`. A
lock written by a newer `rb` makes Rootbeer run that newer release instead.

## Update Rootbeer

`rb self-update` is `rb update rootbeer`. It moves Rootbeer wherever it's
installed, your configuration's lock included, and a pinned version stays
pinned. When nothing installed Rootbeer yet, it installs the latest into your
user profile.

## What offline mode covers

`--offline` never contacts the signed index or GitHub, so a saved lock alone is
not enough: package outputs must already be in `/opt/rb`. Rootbeer reports what's
missing instead of downloading it. This includes the 1Password CLI that
[`rb.secret.op`](/reference/secrets) installs, so secret providers that need it
fail offline.

Offline mode controls package resolution and downloads. A tool launched by
`rb run`, or a command in your Lua configuration, can still access the network.

## Using multiple machines

`rootbeer.lock` keeps separate entries for each platform. Applying on another
platform adds that platform's entries and leaves the others alone; `--locked`
fails if this platform has none yet. [Profiles](/guide/profiles) can choose
packages per machine.
