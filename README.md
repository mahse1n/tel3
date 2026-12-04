<p align="center">
  <img src="logo.svg" alt="tel3" width="160">
</p>

# tel3

Telegram as cold storage.

```
tel3 store <file>          # prints an id. the path is the file name
tel3 get <id|path> [-o out]
tel3 ls                    # path, size, id
tel3 rm <id|path>          # deletes the Telegram messages too
tel3 serve                 # WebDAV on 127.0.0.1:8787 for rclone
tel3 groups                # lists every account's chats, with ids
tel3 groups --account a    # lists one account
```

`store`: zstd-compress (streaming) → split into ≤1.9 GB parts → upload parts round-robin across
every group of every account, caption `tel3:<id>:<part>:<sha256>` → save locations in `data/index.json`.

`get`: look up id → download each part with the account that stored it → verify sha256 → join → decompress.

Uses **user accounts** over MTProto (grammers), not the Bot API, so each part can be up to 2 GB.
One `api_id` / `api_hash` is the app. Each `[[accounts]]` entry is a separate Telegram login.

## Setup

1. Get `api_id` / `api_hash` at https://my.telegram.org. One pair covers every account.
2. Create one or more private groups/channels on each account.
3. `cp tel3.example.toml tel3.toml`, fill it in.
4. Run `tel3 groups` once. It logs in each account (phone + code + 2FA) and lists chat ids as `account  id  name`. Put each id in that account's `groups`. Use `tel3 groups --account a` to log in one account.

## Docker

```sh
docker build -t tel3 .
# interactive first run (login prompt):
docker run --rm -it --network host -v $PWD:/work tel3 groups
docker run --rm -it --network host -v $PWD:/work tel3 store /work/big.iso
docker run --rm -it --network host -v $PWD:/work tel3 get <id> -o /work/big.iso
```

Tests (no Rust install needed):

```sh
docker run --rm -v $PWD:/src -w /src rust:1-bookworm cargo test
```

## Proxy

If Telegram is blocked, set a SOCKS5 proxy in `tel3.toml` (MTProto cannot use HTTP proxies):

```toml
proxy = "socks5://127.0.0.1:2080"
```

or `-e TEL3_PROXY=socks5://...`. Use `--network host` in Docker so `127.0.0.1` is your machine.

## rclone

`tel3 serve` speaks WebDAV. One upload or download at a time.

```sh
tel3 serve
rclone config   # type webdav, url http://127.0.0.1:8787/, vendor other
rclone copy ./big.bin tel3: --transfers 1
rclone copy tel3:big.bin ./out --transfers 1
```

A path is the file name, or whatever path rclone sends (`dir/big.bin`). Files stored before paths existed show up as `<id>/<name>`. Storing the same path again replaces that file. Empty folders are not saved.

## Responsibility

tel3 is for storing your own files. It is not for abuse, spam, or anything illegal. If you use it that way, you alone are responsible. The author and contributors are not.

## Notes

- **Back up `data/`.** `index.json` maps ids to messages and records which account holds each part.
  Session files are the logins: `data/tel3.session` for a single account, `data/sessions/<name>.session` when you use `[[accounts]]`.
  Captions also carry id/part/sha256, so the index could be rebuilt from the chats.
- An index written before multi-account treats every part as account `default`. Keep the single-account config, or name one account `default`, to read those files.
- An index written before paths existed lists each file as `<id>/<name>`.
- Disk usage while storing: about 2 parts at a time (one uploading, one being compressed).
  While getting: all compressed parts + output.
- No encryption yet: Telegram cloud chats are not end-to-end encrypted.
- Heavy upload use can cause FloodWait or account bans. Don't keep the only copy of important data here.
- Unofficial. Not affiliated with Telegram. Do not use the Telegram name as the app title or the Telegram logo. Each person must get their own `api_id` at https://my.telegram.org.
- Do not commit `tel3.toml`, `data/`, or `*.session`. Those hold your `api_id`, `api_hash`, and login.
- Licensed under the MIT License. See `LICENSE`.
