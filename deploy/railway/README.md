# MeetKit on Railway

Railway has no incoming UDP, so sound and video travel over its TCP proxy. MeetKit reads the proxy's address
from Railway's own variables, so there is nothing to configure for it.

With the [CLI](https://docs.railway.com/cli), from the `meetkit` folder:

```sh
railway login
railway init
railway add --service meetkit \
  --variables RAILWAY_DOCKERFILE_PATH=deploy/Dockerfile \
  --variables PORT=7880 \
  --variables RAILWAY_DEPLOYMENT_DRAINING_SECONDS=30 \
  --variables "MEETKIT_KEYS=mykey:$(openssl rand -hex 32)"
railway tcp-proxy create --port 7881 --service meetkit
railway domain --port 7880 --service meetkit
railway up . --path-as-root --service meetkit
```

These steps follow Railway's documentation, but haven't been tried on a real account yet.

If you deploy from GitHub instead, set the service's root directory to `meetkit` and add the same variables,
the TCP proxy and the domain in the dashboard. Set the health check path to `/healthz`.

- **Recordings:** the container's disk is lost with every deployment. Send `storage` with
  [every recording](../../docs/recording.md#options), set the `MEETKIT_S3_…` variables
  ([configuration](../../docs/configuration.md#recording)), or attach a volume at `/recordings`.
- **One replica.** A room lives on one server.
- **Check it:** `https://<your domain>/healthz` answers `ok`. If the log says `no TCP proxy found`, the proxy is
  missing or the service hasn't been deployed again since you added it.
- **Networks that only allow port 443** can't reach Railway's proxy port. If your users have such networks, add a
  TURN provider with `MEETKIT_TURN_URLS` and `MEETKIT_TURN_SECRET`, or `MEETKIT_ICE_SERVERS`.
- MeetKit also tries to open UDP from the inside out, with the help of a STUN server. Whether Railway's network
  lets that through isn't known. If it doesn't, nothing breaks. `MEETKIT_STUN_SERVER=off` turns it off.
