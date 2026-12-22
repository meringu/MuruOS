# The web server

`web` gives out files and passes requests on to other servers. `su root pkg install web` installs it. It reads `/etc/web`, or the file that it is started with:

```
listen 80
listen 443 /etc/keys/site.pem /etc/keys/site.key
metrics 9100

files / /home/site
redirect /blog https://blog.example.com

site shop.example.com www.shop.example.com
files /static /home/shop/static
proxy / 10.0.0.5:8080 10.0.0.6:8080
health /healthy
cache 10
```

`web -t FILE` checks a file without starting. Lines in `/etc/start` run when the computer starts, such as `web &`.

| Line | |
|---|---|
| `listen PORT` | takes requests at a port. Only root can use those below 1024 |
| `listen PORT CERTIFICATES KEY` | the same with TLS 1.3. Both are files in the PEM format |
| `metrics PORT` | a port with `/metrics` and `/healthz`, and nothing else |
| `site NAME...` | the lines after it are for requests to these names. Those before the first `site` are for all other names |
| `files PATH FOLDER` | gives out the files of a folder |
| `proxy PATH NAME:PORT...` | passes requests on to one of these servers, without encryption |
| `health PATH` | after `proxy`: asks each server for this every 5 seconds. A status from 200 to 399 within 3 seconds means that it is well |
| `cache SECONDS` | after `proxy`: how long an answer is kept that doesn't say it itself |
| `redirect PATH ADDRESS` | sends browsers on to an address, with what comes after the path |

If several paths fit, the longest one counts. `/api` is for `/api` and `/api/x`, but not for `/apis`. After `#` comes a
comment.

## New settings and new files

- **`kill -HUP NUMBER`** reads the file again. Connections stay open, and so do ports that are in both files. If the new
  file has a mistake, the old settings stay, and a line on the output says what is wrong. New certificates are read too.
- **`kill NUMBER`** closes the ports, waits up to 30 seconds for the answers that have begun, and ends.
- **Snapshots.** A folder can be in a [snapshot](files.md), such as `files / /home/site/.snapshots/v2`. The files of a
  snapshot can't change, so visitors get either all files of a version or none of them. To go back to the version before,
  change the name in the settings and send `HUP`.

## Files

- For a folder it gives out `index.html`. Names that start with a dot aren't given out, except `.well-known`.
- If `page.html.br` or `page.html.gz` is next to `page.html`, browsers that can read it get that one.
- `ETag` has the time and the size of a file, so a browser that has it already gets the status 304. Parts of files work,
  which videos and interrupted downloads need.

## Other servers

- **Which one.** The server with the fewest open requests gets the next one, and they take turns if it is the same number.
- **One that is down.** If a server can't be reached within 5 seconds, another one gets the request. With `health` it gets
  the next request when it is well again, without it after 5 seconds. A request that has been sent already isn't sent to
  a second server, because it could be an order that is then there twice: the browser gets the status 502, or 504 if there
  was no answer for 60 seconds.
- **Headers.** The server gets `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host`. The first one goes on with
  what the browser sent, so only its last address is certain.
- **WebSockets** and other protocols that start with `Upgrade` work.
- **Answers that are kept** are those for `GET` with the status 200 and a `max-age` or `s-maxage`, or with `cache` in the
  settings, up to 1 MB each and 16 MB together. Requests with `Cookie` or `Authorization` always go to the server, and
  answers with `Set-Cookie`, `private` or `no-store` aren't kept. `X-Cache: hit` is in an answer that was.

## What it reports

Each request is a line of JSON on the output:

```json
{"time":"2026-12-22T10:00:00Z","client":"10.0.0.9","method":"GET","host":"shop.example.com","path":"/","via":"10.0.0.5:8080","status":200,"bytes":5120,"ms":12}
```

`bytes` includes the headers. 499 is the status if the browser ended the connection before the answer was complete. There
are also lines with `event`: `start`, `reload`, `stop`, `end`, `certificate`, and `up` and `down` for a server.

`/metrics` has the numbers of requests, bytes, milliseconds, connections, and of answers from the cache, and which servers
are up, in the form that Prometheus reads. `/healthz` gives the status 200, or 503 once the server is ending.

## Limits

It has HTTP/1.1 and 1.0, up to 1000 connections at the same time, and heads of requests up to 32 KB. HTTP/2 isn't there;
browsers use HTTP/1.1 then. Certificates have to be renewed by another program.
