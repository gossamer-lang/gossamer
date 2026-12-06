# web_service_full

A complete, runnable HTTP service that exercises the production-stack
shape end to end and behaves identically on every tier (bytecode VM,
Cranelift JIT, LLVM AOT):

- Routing with path parameters (`std::http::router`)
- A JSON API over typed structs (`std::encoding::json`)
- An HTML page from `src/notes.html`, embedded at build time and escaped by
  context (`std::html::template`)
- Structured JSON logging (`std::slog`)
- Readiness and graceful shutdown on `SIGINT` / `SIGTERM` (`std::lifecycle`)

The notes live in a seeded in-memory list so the example runs anywhere. A
real service would keep them in a database through `std::database::sql`.
Reads come from the seed; create and delete answer the way a REST front end
does.

## Endpoints

| Method   | Path             | Notes                              |
|----------|------------------|------------------------------------|
| `GET`    | `/health`        | `200 ok`                           |
| `GET`    | `/notes`         | List every seeded note as JSON.    |
| `POST`   | `/notes`         | Create a note from a JSON body.    |
| `GET`    | `/notes/{id}`    | Single note by id (`200` / `404`). |
| `DELETE` | `/notes/{id}`    | Delete by id (`204` / `400`).      |
| `GET`    | `/notes.html`    | HTML listing (escaped).            |

The `{id}` segment is a router path parameter, read back in the
handler with `r.path_int("id") -> Option<i64>`.

## Running

```
gos run src/main.gos            # VM and JIT
gos run --native src/main.gos   # native build

curl -i http://localhost:8080/health
curl -i http://localhost:8080/notes
curl -i -X POST http://localhost:8080/notes -d '{"body":"hello"}'
curl -i http://localhost:8080/notes/2
curl -i -X DELETE http://localhost:8080/notes/2
curl -i http://localhost:8080/notes.html
```

Structured logs go to stderr, one JSON object per line. Ctrl-C or `SIGTERM`
logs the shutdown and exits cleanly.

## Testing

```
gos test
```

The unit tests cover the seed lookup, JSON encoding and decoding, and the
HTML page's escaping, without binding a socket.
