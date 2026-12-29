# MeetKit on bunny.net

Magic Containers runs MeetKit with two endpoints:

- **CDN endpoint** for the API, WebSocket and HLS, with HTTPS and a hostname
- **Anycast endpoint** ($2 a month) for sound and video: UDP on 7882, and TCP on 443, which strict
  networks allow. Traffic on it doesn't pass bunny's DDoS protection.

1. Build the image for `linux/amd64` and push it to a registry, such as GitHub's:

   ```sh
   docker build --platform linux/amd64 -f deploy/Dockerfile -t ghcr.io/NAMESPACE/meetkit:0.1.0 .
   docker push ghcr.io/NAMESPACE/meetkit:0.1.0
   ```

2. In [app.json](app.json), replace `REGION`, `NAMESPACE` and `KEY:SECRET`. `bunny apps regions list` shows the
   regions. `imageRegistryId` is `github` or `dockerhub` for public images. For a private one, connect the registry
   in the dashboard and use its id. Don't commit the file with your secret in it.

3. Create the app and find its Anycast address:

   ```sh
   bunny api POST /mc/apps < app.json
   bunny apps endpoints list --id APP_ID
   ```

4. Tell MeetKit that address:

   ```sh
   bunny apps env set MEETKIT_PUBLIC_IP 203.0.113.7 --id APP_ID
   bunny apps env set MEETKIT_TCP_ADVERTISE 203.0.113.7:443 --id APP_ID
   ```

5. Turn on WebSockets for the endpoint's pull zone: Pull Zone → General → WebSockets. Each person in a meeting
   keeps one open, and new zones allow 500, so raise that for bigger webinars. bunny charges $0.235 per million
   connection-minutes.

6. `https://<your hostname>/healthz` answers `ok`.

You can do the same by hand in the dashboard: one container, the two endpoints with the ports above, and one
instance in one region.

- **One instance, one region.** A room lives on one server, so keep both limits at 1. Pick the region closest
  to most of your users.
- **Recordings** go to the volume, 10 GB here. For more, set the `MEETKIT_S3_…` variables
  ([configuration](../../docs/configuration.md#recording)) and remove the volume. bunny Storage's
  [S3 preview](https://docs.bunny.net/storage/s3) works as well as R2 or AWS.
- **Updates:** with a volume, bunny stops the old instance before it starts the new one, so people reconnect after a
  short break. Without one, both run for a moment. The old one sends people away, and they may need a few
  tries to reach the new one.
- Apps made before February 2026 only get 1 second to stop. Set `terminationGracePeriodSeconds` to 30.
- **Costs** (December 2026): $0.02 per CPU-hour used, $0.005 per GB of memory and hour, traffic from $0.01 per GB in
  Europe and North America.

`app.json` follows bunny's API description, but hasn't been tried on a real account yet.
