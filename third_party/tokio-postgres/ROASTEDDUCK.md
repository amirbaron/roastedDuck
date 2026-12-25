# Local driver patch

Vendored tokio-postgres 0.7.18, retaining the upstream MIT and Apache licenses.
The registry crate SHA-256 is `a528f7d280f6d5b9cd149635c8705b0dd049754bc67d81d31fa25169a93809d3`.

The crate only establishes and cancels connections here. Statements run over the
session protocol of `crates/postgres`, which hands every result to the engine
without copies and works as libpq does (one request at a time, on the thread that
asks for it).

`Connection::into_stream` gives up a connection right after its startup and returns
its socket, its TLS state and the bytes that were read ahead. `Socket::into_std`
returns the socket of the standard library. `MaybeTlsStream` and `StdSocket` are
exported for them. Cancelling waits for the server to close the connection, as
`PQcancelBlocking` does, so that a cancellation cannot reach the next statement.

The supplied-token OAuth transport adds a hidden handler to Config and supports
OAUTHBEARER discovery, same-endpoint reconnect and the final AuthenticationOk.
Token selection and issuer/error validation live in crates/postgres, matching the
libpq 18.3 bundled by the pinned DuckDB PostgreSQL extension. Config Debug redacts
the handler. The driver enforces require_auth before credentials are sent and
rejects OAuth when channel binding is required. TLS still uses the existing
connector; discovery does not bypass hostname verification. No libpq plugin,
device authorization flow or C++ extension loader is included.

Changed source files (against the registry archive): cancel_query_raw.rs, config.rs,
connect.rs, connect_raw.rs, connection.rs, lib.rs, maybe_tls_stream.rs and socket.rs;
oauth.rs is added.
Licenses are unchanged.
