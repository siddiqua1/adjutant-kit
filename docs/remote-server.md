# Remote server

`adjkit-remote` is one server for several applications. For each of them, it offers signed releases with their files, and collects telemetry. The applications know nothing about each other.

The routes are listed in the documentation of the crate (`cargo doc -p adjkit-remote --open`).

## Configure

The program reads one JSON file. [`example-config.json`](../crates/adjkit-remote/example-config.json) shows every setting, with values for a server that runs in a container behind a reverse proxy.

| Setting | Meaning |
|---|---|
| `listen` | Address and port. The default is `127.0.0.1:8080`; use `0.0.0.0:8080` in a container. |
| `data_dir` | Folder for releases and events. Every application gets a folder of its own. |
| `trusted_proxies` | Number of reverse proxies in front of the server, see [Reverse proxy](#reverse-proxy). |
| `apps.<app_id>.signing_key` | Where the private key for releases is. |
| `apps.<app_id>.admin_token` | Where the password for publishing is. Without one, the admin routes do not exist. |
| `apps.<app_id>.telemetry` | Events that the application may send, and limits. Without this, it cannot send any. |

An application that is not in the file gets 404 for everything.

**Secrets** are never in this file. It only says where they are: `{ "file": "/run/secrets/token" }` or `{ "env": "SAMPLE_APP_TOKEN" }`. The server refuses to start if one is missing.

The commands in this guide run in the root of the repository. Git ignores what belongs to your own server there: `*.key`, `admin-header`, and `config.json`.

**Signing key.** Create one for each application on a computer you trust:

```sh
cargo run --release -p adjkit-remote -- keygen sample-app.key
```

This writes the private key to the file and prints the public key, which belongs into the application. Keep a backup of the private key. Without it, installed applications cannot be updated any more.

**Admin token.** Any random text with at least 32 characters, for example from `openssl rand -hex 32`. Every application has its own.

**Telemetry.** `events` lists what the application may send, with the same names and types as the `TelemetrySchema` in the application. The documentation of `FieldRule` in `adjkit-obs` explains all types. Everything else is refused, and so are events with something that looks like a password, a token, or the path of a home folder. Other private data is not recognized, so allow text only where a list of values (`one_of`) does not work. All limits have defaults, which are the values in the example. Applications do not repeat refused events, so do not set `max_events_per_request` below 50 or `max_body_bytes` below 800 KiB.

## Deploy

The [`Dockerfile`](../crates/adjkit-remote/Dockerfile) builds a small image. Run this in the root of the repository:

```sh
docker build -f crates/adjkit-remote/Dockerfile -t adjkit-remote .
docker run -d --name adjkit-remote --restart unless-stopped \
    -p 127.0.0.1:8080:8080 \
    -v "$PWD/config.json:/etc/adjkit-remote/config.json:ro" \
    -v "$PWD/sample-app.key:/run/secrets/sample-app-signing-key:ro" \
    -e SAMPLE_APP_ADMIN_TOKEN \
    -v adjkit-data:/data \
    adjkit-remote
```

- The server runs as user 10001, who must be able to read the key file (`chown 10001 sample-app.key`). If your platform only has environment variables for secrets, use `env` for the key as well.
- The configuration contains no secrets, so it can also be part of an image of your own.
- `/data` must survive an update of the container. It has the releases with their files, and the events. Applications remember the newest release they saw and ignore older ones, so do not go back to an old copy without publishing again.
- `GET /health` answers with 200 while the server runs. The image checks this on port 8080. To use another port, change the first number of `-p` and not `listen`.
- The server stops on Ctrl+C or `SIGTERM`. It waits up to ten seconds for requests that are not done.
- The log goes to the standard error output. `RUST_LOG` changes how much it says; the default is `info`.

Without a container, set `listen` to `127.0.0.1:8080` and choose your own `data_dir` and place for the key. Then run `cargo run --release -p adjkit-remote -- serve config.json`.

### Reverse proxy

The server speaks plain HTTP. Put a reverse proxy in front of it for HTTPS, and make sure that nobody can reach the port of the server without the proxy. Applications refuse an address without HTTPS, unless it is on the same computer.

The server limits how often one address can send telemetry. Behind a proxy, it only sees the address of the proxy, unless you set `trusted_proxies` to the number of proxies. It then reads `X-Forwarded-For` from the end, where your own proxies add the address they see. What the sender wrote at the start does not count. If the number is too high, a sender can pretend to be someone else. If it is too low, all senders share one limit. Addresses are never stored or logged.

With Caddy (`"trusted_proxies": 1`):

```
releases.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

With nginx (`"trusted_proxies": 1`), inside a `server` block:

```
client_max_body_size 512m;
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_request_buffering off;
}
```

The size is for uploads of releases, which can have up to 512 MiB per file.

Downloads are not limited, because a proxy or a content network is better at it. Files keep their content under the same name, so they can be cached forever.

## Publish a release

The examples use these names:

```sh
server=https://releases.example.com/v1/apps/sample-app
# In a file, the token does not show up in the list of running programs. Only you can read it.
(umask 077 && printf 'Authorization: Bearer %s' "$SAMPLE_APP_ADMIN_TOKEN" > admin-header)
```

1. If there is new data, turn the folder into a data pack:

   ```sh
   cargo run --release -p adjkit-remote -- pack data/north example-plugin-north-42.pack
   ```

2. Upload the files. Give every new file a new name, for example with the version in it, because the server never replaces a file.

   ```sh
   curl --fail-with-body -H @admin-header -T sample-app-1.1.0.exe "$server/admin/files/sample-app-1.1.0.exe"
   curl --fail-with-body -H @admin-header -T example-plugin-north-42.pack "$server/admin/files/example-plugin-north-42.pack"
   ```

   The server answers with the name, checksum, and size of each file. Compare the checksum with your own copy, for example with `sha256sum`.

3. Describe the release in `release.json`, with these answers:

   ```json
   {
     "core_version": "1.1.0",
     "release_notes": "Searching is faster.",
     "min_supported_version": "1.0.0",
     "downloads": {
       "windows-x86_64": {
         "file_name": "sample-app-1.1.0.exe",
         "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
         "size_bytes": 12345678
       }
     },
     "plugins": {
       "example-plugin": {
         "version": "0.3.0",
         "data_packs": {
           "north": {
             "version": "42",
             "file_name": "example-plugin-north-42.pack",
             "sha256": "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed",
             "size_bytes": 2345678
           }
         }
       }
     }
   }
   ```

4. Publish it:

   ```sh
   curl --fail-with-body -H @admin-header --data-binary @release.json "$server/admin/publish"
   ```

The server checks the files, signs the release, and replaces the old one at once. If anything is wrong, the old release stays. The answer is the complete new release.

**Only say what changes.** Everything that is missing in the request stays as it is, and `null` removes something. This publishes new data and nothing else:

```json
{
  "plugins": {
    "example-plugin": {
      "data_packs": {
        "north": {
          "version": "43",
          "file_name": "example-plugin-north-43.pack",
          "sha256": "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed",
          "size_bytes": 2345679
        }
      }
    }
  }
}
```

There are two exceptions. A new version of the application or of one of its plugins removes the old `downloads`, because those files have the old version in them. So list the files for all platforms again. A new `core_version` also removes the old `release_notes`.

**Files on another server.** Add `"url": "https://…"` to a file, and do not upload it. The server cannot check such a file. The applications can, because the size and checksum are part of the signed release.

**Known problems.** This tells people about a problem without a new version. It replaces the whole list, so `[]` removes everything:

```sh
curl --fail-with-body -H @admin-header -T advisories.json "$server/admin/advisories"
```

```json
[
  {
    "id": "slow-search",
    "severity": "degraded",
    "summary": "Searching is slow with the data from today. We are working on it.",
    "url": "https://example.com/slow-search",
    "affects": [{ "plugin_id": "example-plugin", "region": "north", "data_versions": ["42"] }]
  }
]
```

The severity is `info`, `degraded`, or `broken`. Without `affects`, everyone sees it.

**Going back.** Applications do not replace something with an older version. Publish the old content as a new version instead. The only exception is an application that asks for one exact version of its data: it takes this version even if it is older.

**Old files.** The server never deletes files, because applications may still be downloading them. Delete the ones you do not need any more in `<data_dir>/<app_id>/files`. Everyone who knows the name of a file can download it, even before it is published.

## Use it in the application

The feature `client` of `adjkit-release` has the other side. It needs the address of the server and the public key:

```rust
let config = UpdaterConfig::new("sample-app", env!("CARGO_PKG_VERSION"), &data_dir)
    .with_server("https://releases.example.com", [public_key]);
```

For telemetry, give the same address to `TelemetryConfig` in `adjkit-obs`.

## Change the keys

**Admin token.** Replace the secret and restart the server. A container keeps the environment variables that it was created with, so remove it and create it again. Until then, the old token stays valid.

**Signing key.** Applications only accept keys they know, so this takes two releases:

1. Create the new key with `keygen`.
2. Publish a version of the application that trusts both public keys. It is still signed with the old key.
3. Wait until enough people have it. Everyone with an older version has to update by hand after the next step.
4. Stop the server and replace the private key. Then sign the current release with the new key, and start the server again:

   ```sh
   cargo run --release -p adjkit-remote -- sign-again config.json sample-app <old public key>
   ```

   For a container, take the command that creates it and leave out `-d`, `--name`, `--restart`, and `-p`. Add `--rm` instead, and this after the name of the image: `sign-again /etc/adjkit-remote/config.json sample-app <old public key>`.

   The server does not start without this step. It never signs a release that somebody else may have put into its folder, and the old public key proves where the release came from.
5. Remove the old public key in the next version of the application.

If someone else may have the old private key, do not wait with step 4. They can sign releases that installed applications accept until these know the new key only.

## Telemetry

Events are in `<data_dir>/<app_id>/telemetry`, with one file per day and one event per line. The day in the name is the day when they arrived. The server adds nothing to an event, neither the address of the sender nor the time.

- `GET /v1/apps/<app_id>/stats` has the numbers of events and runs for each day. Everyone can see it.
- Files are deleted after `keep_days`: when the server starts, and when the first events or the first request for `stats` of a new day arrive. If you remove `telemetry` from an application, delete its folder yourself.
- Once all files together reach `max_total_bytes`, the server refuses new events with 507 and says so in the log. Applications keep their events and try again later. Releases are not affected. To make space, delete the files of some days. The server notices it by itself. Anyone can send events that fit the schema, so do not treat the numbers as proof of anything, and expect that somebody may reach this limit on purpose.
- A bad event does not cost the good ones in the same request. The answer says how many were `accepted`, already there (`duplicates`), or `refused`.

## Add more routes

`adjkit_remote::router` returns a normal axum router. A program of your own can merge it with more routes, and run everything with `adjkit_remote::serve`. The documentation of the crate has an example.
