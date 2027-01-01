# The Vinkje socket protocol

The background service `vinkjed` answers the command line tool, the app and
the file manager plugins over a local socket. This page is the whole
protocol, so that a plugin in any language can speak it.

## Transport

| Platform | Address |
| --- | --- |
| Linux | the Unix socket `$XDG_RUNTIME_DIR/vinkje/v.sock` (without a runtime folder: `~/.local/share/vinkje/v.sock`) |
| macOS | the Unix socket `v.sock` in `~/Library/Group Containers/group.io.github.berendkleinhaneveld.vinkje/` |
| Windows | the named pipe `\\.\pipe\vinkje-<user name>` |

`VINKJE_SOCKET` overrides the address. The Unix socket can only be opened
by the user who owns it.

Each message is one JSON object on one line, in UTF-8.

A request names a method and carries an `id` of the client's choosing:

```json
{"id": 7, "method": "status", "params": {"path": "/home/b/Vinkje/Nextcloud/a.txt"}}
```

The answer carries the same `id` and either a `result` or an `error`:

```json
{"id": 7, "result": {"state": "synced", "account": "nextcloud", "path": "a.txt"}}
{"id": 8, "error": {"code": "not_found", "message": "there is no account `x`"}}
```

Requests on one connection run side by side, so answers can arrive in
another order than the requests. Error codes are `bad_request`,
`not_found`, `refused` (the message says why, for a person), `auth`,
`unavailable` and `internal`. The `fp.*` methods use the codes listed with
them.

After `subscribe`, the service also sends events on the connection. They
have no `id`:

```json
{"event": "changed", "params": {"account": "nextcloud"}}
```

| Event | Meaning |
| --- | --- |
| `changed` | Something about the account changed: its state, the state of a file, its lists. Ask again for what you show. |
| `accounts` | An account was added, removed or signed in again. |
| `settings` | The settings changed, including pause and resume. |
| `resync` | The client was too slow and missed events. Ask again for everything. |

The protocol version is 1. It goes up only when the meaning of an existing
message changes; new methods, fields and events do not raise it, so ignore
what you do not know.

## Methods

Where a method takes a *target*, it is either `{"account": id, "path":
"relative/path"}` or `{"path": "/absolute/local/path"}`.

### General

| Method | Params | Result |
| --- | --- | --- |
| `version` | | `{version, protocol}` |
| `subscribe` | | `{protocol}`, and events from then on |
| `status` | | `{paused, version, accounts: [account]}` |
| `status` | `{path}` | `{state, account, path}`, or `{state: "unknown"}` outside every synced folder |
| `status` | `{paths: [...]}` | `{states: [...]}`, one entry per path as above |
| `sync` | `{account?}` | starts a pass now |
| `pause`, `resume` | `{account?}` | one account, or everything |
| `shutdown` | | stops the service |

An *account* is `{id, kind, service, name, user, folder, mode, server,
phase, message, last_sync, last_report, paused, running, problems,
conflicts, waiting_folders, deletes_waiting, bytes_up, bytes_down}`.
`phase` is one of `starting`, `syncing`, `up_to_date`, `paused`, `offline`,
`needs_sign_in`, `error`. `mode` is `folder` or `file_provider`.

The `state` of a path is one of `synced`, `syncing`, `online_only`,
`excluded` (deselected for this device), `ignored` (matches an ignore
pattern), `error`, `paused` (only for the top of an account) and `unknown`.

### Accounts

| Method | Params | Result |
| --- | --- | --- |
| `account.add` | `{kind, server?, name?, folder?, remote_root?, drive_id?, mode?}` | `{pending, url}`: open `url` in a browser, then call `account.add_wait` |
| `account.add` | the above with `user` and `app_password` (Nextcloud) or `refresh_token` (Dropbox, Google) | `{account}` at once, without a browser |
| `account.add_wait` | `{pending, timeout_secs?}` | `{account}` once the user finished in the browser |
| `account.reauth` | `{account}` plus the same optional credentials | as `account.add`, for an existing account |
| `account.remove` | `{account}` | `{removed, folder, files_kept}`. Local files stay. |
| `account.info` | `{account}` | `{name, email, used, total}` |

`kind` is `nextcloud`, `dropbox` or `google`.

### Selective sync and files

| Method | Params | Result |
| --- | --- | --- |
| `selection.tree` | `{account, path}` | `{items: [{id, name, path, is_folder, size, selection}]}` for one folder. `selection` is `included`, `excluded`, `partial` or `waiting`. |
| `selection.set` | target, `selected` | Deselecting removes the folder from this device and keeps it on the server. It is refused while the folder holds changes that were not uploaded yet. |
| `selection.answer` | target, `sync` | Answers whether a new large folder should sync. |
| `pin` | target | Always keep on this device. |
| `free` | target | `{freed}`: give back the space, where the platform has online-only files. |
| `share_link` | target | `{url}` |
| `confirm_deletes` | `{account}` | Lets a large number of deletions go ahead. |

### Lists

`activity` `{account?, limit?}`, `conflicts` `{account?}` and `problems`
`{account?}` return `{items: [...]}`, newest first, each item with
`account`, `account_name`, `path` and `local_path`. `conflicts.dismiss`
takes `{account, id}`.

### Settings

`settings.get` returns `{settings, apps, apps_available, secret_store,
config_file, default_ignore}`. `settings.set` takes `{settings?: {...},
apps?: {...}}` with only the keys to change, and returns the same as
`settings.get`.

| Setting | Meaning |
| --- | --- |
| `poll_seconds` | How often to ask a service that cannot announce changes. |
| `upload_limit_kbps`, `download_limit_kbps` | 0 is unlimited. |
| `ignore` | Patterns added to the built-in ignore list. |
| `token_store` | `auto`, `keyring` or `file`. |
| `big_folder_mb` | A new top-level folder larger than this waits for a yes. 0 never asks. |
| `transfers` | Files transferred at the same time. |
| `paused` | Everything is paused. |

`apps` holds `google_client_id`, `google_client_secret`, `dropbox_app_key`
and `dropbox_app_secret`.

### For the macOS File Provider extension

These serve accounts in `file_provider` mode. Ids are the service's own
item ids; the top of the account is `root`.

| Method | Params | Result |
| --- | --- | --- |
| `fp.item` | `{account, id}` | item |
| `fp.enumerate` | `{account, container, page?}` | `{items, next?}` |
| `fp.anchor` | `{account}` | `{anchor}` |
| `fp.changes` | `{account, anchor}` | `{updated, deleted, anchor, more, expired}` |
| `fp.fetch` | `{account, id}` | `{item, path}`: the content is in the file at `path`, which the caller takes away |
| `fp.create` | `{account, parent, name, is_folder, content?, mtime}` | item |
| `fp.modify` | `{account, id, base_version?, parent?, name?, content?, mtime}` | item |
| `fp.delete` | `{account, id, base_version?}` | |
| `fp.share_link` | `{account, id}` | `{url}` |

An item is `{id, parent, name, is_folder, size, mtime, content_version,
metadata_version, is_link}`. Error codes: `no_such_item`,
`version_conflict` (the item changed on the server since `base_version`),
`name_taken`, `not_signed_in`, `unreachable`, `quota_exceeded`, `other`.

## Trying it

```sh
printf '{"id":1,"method":"status"}\n' | nc -U "$XDG_RUNTIME_DIR/vinkje/v.sock"
vinkje watch        # prints events as they happen
vinkje status --json
```
