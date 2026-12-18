# mobius 0.18.11

Adds an optional sandboxed Python Code Mode (`monty`) to the tools middleware so models can batch and compose tool calls under the existing approval policy and sandbox rules. Updates Rust dependencies to resolve security advisories and yanked crates (`rusqlite 0.44`, `sha2 0.11`, `base64 0.23`, `diffy 0.5.2`, `rustls 0.23.49`, `serde_json 1.0.157`, `url 2.5.9`), and uses ASCII `"mobius"` for `X-OpenRouter-Title` under RFC 9110 / `http 1.6.0`.
