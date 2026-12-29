# Queue episodes from a remote agent

The optional Streamable HTTP server uses one shared Bearer key. It can submit public URLs, read job progress and check the daily allowance. Only the existing Telegram worker can download, transcribe or deliver a programme. No second Telegram poller is needed.

## Set up

1. Configure the Telegram worker and its owner as in the [project README](../README.md). Add the following section to the same private config, using the bot's numeric ID and a group created by the owner. The service never accepts a chat, topic, downloader, file upload or processing options from an MCP client.

   ```toml
   [telegram.mcp]
   bot_id = 12345678
   chat_id = -1001234567890
   daily_seconds = 18000
   # restricted_downloader = "/absolute/path/to/public-network-only-wrapper"
   ```

2. For generic sites, configure a downloader that enforces public destinations for **every** request, including redirects and child processes. An MCP-specific path overrides the Telegram downloader. When neither is configured, only direct public YouTube and X links are accepted. Do not submit signed links or private content. Group delivery can trigger Notion and public archives.
3. Start the updated Telegram worker. Use a dedicated Python environment with `pip install -r mcp/requirements.txt`. Put the matching pod2notion executable on PATH. The gateway needs read access to the configuration and bot state and write access only to the bot's `mcp-inbox/` directory. Do not pass the Telegram token or ASR credentials to the gateway.
4. Generate a random URL-safe key from at least 32 random bytes. Keep it in a secret manager. Set `POD2NOTION_MCP_SHA256` to the lowercase SHA-256 hex digest of the key without a newline. Set `POD2NOTION_MCP_HOST` to the public hostname. Run one worker behind an HTTPS reverse proxy preserving Host and Authorization.

   ```sh
   uvicorn server:app --app-dir mcp --host 127.0.0.1 --port 18757 \
     --no-access-log --no-proxy-headers --ws none --log-level critical
   ```

5. Configure a remote MCP client for `https://YOUR_HOST/mcp` with the header `Authorization: Bearer YOUR_KEY`. Browser origins, query strings, duplicate credentials and non-POST requests are rejected. The service caps authenticated requests at 90 a minute and the body at 128 KiB. Keep the upstream HTTPS gateway and logs private. To revoke access, stop the gateway and rotate the digest and client key. Stopping ingress does not cancel accepted work.

## Tools

- `submit_episodes({"urls":["https://example.org/a","https://example.org/b"]})` accepts 1–16 links. It validates the whole batch, deduplicates by the Telegram canonical URL and returns a `jobs` array in input order. Store the `job_id` for each entry. Submitting a recorded URL does not replay it. The durable inbox holds at most 32 waiting entries.
- `get_episodes({"job_ids":["…"]})` returns up to 16 statuses, without group IDs, file references, transcripts or provider messages. `already_recorded` means an ordinary Telegram job exists. For failed episodes use the bot's recovery instructions in the original group.
- `get_credits({})` returns the local date, limit, used and remaining seconds. All clients share this budget.

The poller takes one MCP episode at a time in submission order. Existing Telegram limits, group authorization, charges and long-episode confirmations still apply. Normal Telegram jobs can run while MCP waits for approval or credit. Before delivery or paid work, the worker reserves the larger of probed source duration and estimated billable seconds, rounded up. This includes cached media. Download failures before reservation cost no MCP credit. Reservations survive failures and retries for that local day. Each paid part rechecks the allowance, including after a day change. The limit controls processing time credits, not the provider's exact invoice.

If the next item fits the daily limit but exceeds the balance, it waits at the head of the queue until local midnight or an operator reset. A single oversized item fails without a paid submission. Ordinary Telegram requests do not spend MCP credits. These local commands require no Telegram key.

```sh
pod2notion telegram mcp credits
pod2notion telegram mcp reset
```

Reset restores the full allowance for today. It preserves the Telegram ASR cost ledger and job history. The public API cannot reset credits. The poller reads updates on its next pass, normally within 30 seconds when idle.

## Offline checks

Run `python -B -m unittest discover -s mcp` in the gateway environment and `just check` for the Rust worker and loopback Telegram tests. Use a private temporary directory. Neither suite needs production keys.
