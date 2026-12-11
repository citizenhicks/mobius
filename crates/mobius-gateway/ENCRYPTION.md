# Transport encryption

**Project policy effective July 1, 2027.** Wherever Möbius controls TLS, it will accept only NIST-standardized post-quantum algorithms for public-key authentication and key establishment. A connection must meet both requirements to proceed. The documented platform exceptions continue to apply where the platform controls the protocol or TLS negotiation.

The paired gateway channel already uses ML-DSA-65 to authenticate the gateway, standalone ML-KEM-768 to establish session keys, and AES-256-GCM to encrypt application data. [NIST signature standard (FIPS 204)](https://csrc.nist.gov/pubs/fips/204/final) · [NIST key-establishment standard (FIPS 203)](https://csrc.nist.gov/pubs/fips/203/final)

## Current connection policy

| Connection | Key exchange and peer authentication |
| --- | --- |
| Möbius client ↔ gateway, through a relay | TLS 1.3, standalone ML-KEM-768, and a paired ML-DSA-65 public key. The relay forwards encrypted records. Pairing, login, chat, remote desktop and gateway-carried audio share this channel. |
| Möbius client ↔ direct TLS gateway | The same pure profile with a hostname-verified ML-DSA-65 certificate chain and an independently installed CA. |
| Gateway ↔ model API, OAuth endpoint or provider WebSocket | The configured provider client offers standalone and hybrid ML-KEM and can negotiate conventional TLS 1.3 or TLS 1.2. It verifies the destination certificate and hostname. This applies to the provider operation, including custom provider base URLs. |
| Incoming third-party HTTPS webhooks | One ML-DSA-65 identity serves the port. The listener chooses pure when offered. Hybrid is available only to HTTP/1.1 webhook senders. |
| Generic external HTTPS, runtime downloads and extension Git | TLS 1.3 and AES-256-GCM. Either standalone ML-KEM-768 or X25519MLKEM768 is required. Both accept a verified ML-DSA-65, RSA or ECDSA identity. Git operations at exactly `github.com:443` can negotiate conventional TLS and trust public CAs only. |
| Gateway relay over WSS | The Rust client requires the ordinary external TLS profile. Quick Tunnel relays on port 443 trust public CAs only. Self-hosted relays can also use operator roots. The paired channel runs inside WSS. The external `cloudflared` process negotiates its own tunnel transport. |
| Managed npm install | Only the Playwright tarballs pinned in the gateway lockfile may use conventional HTTPS at `registry.npmjs.org:443`. The gateway verifies the hostname and public CA chain, refuses redirects, and npm checks each SHA-512 integrity hash. Custom registries require the ordinary external TLS profile. |
| Direct WebRTC call media | WebRTC negotiates its own DTLS-SRTP session with the media provider. It has no Möbius PQ guarantee. |
| Local operator TCP and stored data | Local TCP uses an operator credential on loopback. Transport encryption ends at each application endpoint. Disk, backup and operating-system protections have separate owners. |

Pure gateway TLS uses AES-256-GCM with SHA-384. On generic external connections, either form of ML-KEM protects recorded traffic against later key recovery. Standalone ML-KEM with an RSA or ECDSA certificate provides post-quantum key exchange only. A fully post-quantum connection also authenticates the peer with ML-DSA-65. A new remote session on either gateway transport proves knowledge of the pairing credential in both directions using HMAC-SHA-256 over that session's TLS exporter. Upgrading from the Noise release requires pairing again. Programs launched by an agent, external browsers and the operating system use their own network stacks. The manual macOS updater relies on Apple Developer ID and notarization. See the [gateway installation guide](README.md#direct-tls) for trust anchors and listener setup.

## Transport measurements

On an established connection, a 26-byte prompt used 309 bytes of TLS records with either the hardened hybrid baseline or the pure gateway. Across 80 streamed chat turns per build on a simulated 60 ms RTT, 10 Mb/s link, median delivery of the first visible text was 68.64 ms with hybrid and 69.21 ms with the final pure build. Fresh inner handshakes used 2,907 bytes with hybrid and 8,018 bytes with pure. The benchmark used a local deterministic model on an Apple M4 Max.

In a separate release-build comparison of the outbound policy change, the median time to first visible text was 69.62 ms before and 69.18 ms after (p95 71.01 and 71.20 ms). Each build completed 80 chat turns over the simulated link. The prompt used 309 encrypted bytes and the inner handshake used 8,018 bytes in both builds. The local model isolates gateway and tunnel overhead from public model latency.

## Provider compatibility

On **2026-12-03** the production Rust provider client reached every built-in provider’s public host from one network. The table records the TLS version, key exchange and cipher negotiated by each host. The client offered ML-KEM-768 and X25519MLKEM768 before conventional groups. Separate OpenSSL 4.1.0 probes forced TLS 1.3, AES-256-GCM and standalone ML-KEM-768, once with RSA/ECDSA authentication and once with ML-DSA-65. No tested provider completed either standalone probe. DeepSeek timed out on both. No prompts, credentials or paid requests were sent.

| Provider | Tested host | Production TLS and key exchange |
| --- | --- | --- |
| OpenAI API and Live | `api.openai.com` | 1.3, hybrid, AES-256-GCM |
| Codex login and API | `auth.openai.com`, `chatgpt.com` | 1.3, hybrid, AES-256-GCM on both |
| Anthropic | `api.anthropic.com` | 1.3, hybrid, AES-256-GCM |
| Mistral | `api.mistral.ai` | 1.3, hybrid, AES-256-GCM |
| Kimi | `api.moonshot.ai` | 1.3, hybrid, AES-256-GCM |
| DeepSeek | `api.deepseek.com` | 1.3, hybrid, AES-128-GCM |
| OpenRouter | `openrouter.ai` | 1.3, hybrid, AES-256-GCM |
| A2Agent | `api.a2agent.me` | 1.3, X25519, AES-256-GCM |
| AI/ML API | `api.aimlapi.com` | 1.2, X25519, AES-128-GCM |
| Tinker | `serving.thinkingmachines.dev` | 1.3, hybrid, AES-256-GCM |

Here **hybrid** means X25519MLKEM768. The separate WebPKI probes verified RSA-PSS authentication at Kimi, DeepSeek and Tinker (probed **2026-12-11**) and ECDSA at the other model hosts. A2Agent and AI/ML API required the provider exception.

| Runtime or Git source | Tested host | Result with the Rust transport for that operation |
| --- | --- | --- |
| Node.js | `nodejs.org` | ECDSA. HEAD for the pinned 26.13.1 macOS ARM64 archive returned 200. |
| npm registry | `registry.npmjs.org` | Cold setup fetched both locked Playwright 1.65.0 tarballs from the default registry and launched Chromium. A separate probe verified TLS 1.2 with X25519 and ECDSA. |
| Playwright Chromium | `cdn.playwright.dev` → `storage.googleapis.com` | RSA-PSS at the redirect and ECDSA at Google Storage. HEAD for Chrome 158.0.8127.18 returned 200 on Linux x64 and macOS ARM64. |
| GitLab, Codeberg and SourceHut | `gitlab.com`, `codeberg.org`, `git.sr.ht` | Each returned a public Git upload-pack advertisement. The Rust client also verified both hops through the GitLab 308 and Codeberg 301 redirects. |
| GitHub | `github.com` | Git transport negotiated TLS 1.3, X25519 and AES-128-GCM and received a public Git upload-pack advertisement (200). |
| Bitbucket | `bitbucket.org` | The required generic Git TLS profile failed before HTTP. |

Custom endpoints must complete the TLS checks for their operation on their own host. Custom provider and ordinary external endpoints can add private trust anchors through `SSL_CERT_FILE`. These results cover the network leg tested. Account authorization, model access, quotas and media negotiation require their own checks.

To check each generic external key exchange independently, use a compatible OpenSSL build. Set `sigs=mldsa65` to require post-quantum authentication as well.

```sh
host=api.openai.com
sigs=mldsa65:ECDSA+SHA256:ECDSA+SHA384:RSA-PSS+SHA256:RSA-PSS+SHA384:RSA-PSS+SHA512:RSA+SHA256:RSA+SHA384:RSA+SHA512
for group in MLKEM768 X25519MLKEM768; do
  openssl s_client -brief -connect "$host:443" -servername "$host" -verify_hostname "$host" \
    -verify_return_error -tls1_3 -ciphersuites TLS_AES_256_GCM_SHA384 -groups "$group" -sigalgs "$sigs" </dev/null
done
```
