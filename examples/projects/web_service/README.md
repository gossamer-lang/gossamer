# web_service example project

A small multi-endpoint HTTP service laid out as a real Gossamer
project (with a `project.toml`). Demonstrates:

- An `http::Handler` impl that dispatches on `request.path`.
- Typed JSON bodies through `json::encode`.
- `#[cfg(test)] mod tests` checking the bodies without a socket.

## Layout

```
web_service/
├── project.toml
├── README.md
└── src/
    └── main.gos     server bootstrap, routes, JSON bodies, tests
```

## Run

```sh
cd examples/projects/web_service
gos run src/main.gos
curl http://localhost:8080/health
curl http://localhost:8080/users
curl 'http://localhost:8080/echo?msg=hi'
```

## Test

`gos test` with no arguments walks up to the nearest
`project.toml` and discovers every `.gos` file under `src/`:

```sh
cd examples/projects/web_service
gos test
```
