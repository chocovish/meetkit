# Deployment

MeetKit is one container without a database. It needs three ports:

| Port | For | Needs |
|---|---|---|
| 7880 TCP | HTTP API, WebSocket, HLS | HTTPS in front of it. Browsers only allow cameras on HTTPS pages, and those can't open plain `ws://`. |
| 7882 UDP | sound and video | to be reachable directly |
| 7881 TCP | sound and video where UDP is blocked | to be reachable directly, without TLS or an HTTP proxy |

```sh
docker build -f deploy/Dockerfile -t meetkit .
docker run -p 7880:7880 -p 7881:7881 -p 7882:7882/udp \
  -e MEETKIT_KEYS=mykey:$(openssl rand -hex 32) -e MEETKIT_PUBLIC_IP=203.0.113.7 \
  -v recordings:/recordings meetkit
```

## Which host?

| | bunny.net | Railway | A server of your own |
|---|---|---|---|
| UDP | yes, with an Anycast endpoint | no incoming UDP | yes |
| TCP | yes, on any port, so also 443 | yes, through its TCP proxy on a port it picks | yes |
| Traffic out, per GB | $0.01 in Europe and North America, $0.03 in Asia | $0.05 | |
| Also | $2 a month for the Anycast address | | |
| Steps | [deploy/bunny](../deploy/bunny/README.md) | [deploy/railway](../deploy/railway/README.md) | above, plus an HTTPS proxy such as Caddy |

**bunny.net suits meetings better,** because UDP keeps delays short when packets get lost. There you need an
Anycast endpoint and not only TCP: give it the UDP and the TCP port. **Railway works over TCP.** That is fine
on good connections and stutters more on bad ones. (Prices as of December 2026.)

Traffic is what costs money. A meeting of four with 720p cameras sends out at most about 9 GB an hour, and 3 GB if
everyone watches small tiles. A webinar camera watched directly by 100 people is up to 75 GB an hour.

## How people get through

Each browser tries these at the same time and takes the best that works:

1. **UDP**
2. **TCP**, for networks that block UDP
3. **A TURN relay**, if you configure one. Company networks sometimes allow only port 443, and a relay with
   TLS on port 443 gets through. So does our own TCP port if the host lets you publish it as 443.
4. **HLS**, for webinar viewers when nothing else works

If UDP stops working in the middle of a meeting, TCP takes over within seconds. After a change of network, such as
from Wi-Fi to mobile, the client reconnects by itself and keeps its place in the room.

To see what someone's network allows, use `checkNetwork()`. In a running meeting, `room.connectionInfo()` shows
the way that is in use.

## Several servers

One server does calls and makes the videos of its recordings. When that isn't enough, see [Scaling](scaling.md): what
fills up first, streams for big audiences, [separate recorders](separate-recorders.md) and several call servers.

## Checklist

- **Give it time to stop.** On `SIGTERM` it tells everyone to reconnect, finishes recordings, and makes the videos
  that are ready within 25 seconds. The others are made after the next start. Allow 30 seconds. Railway's default is 0.
- **One room lives on one server.** To run several, [send everyone with the same room name to the same
  one](scaling.md#several-call-servers). Use one instance per service, not several behind one address.
- **Updates interrupt running meetings.** People reconnect to the new version, but chat history, questions and
  polls start over, and recordings end and begin as new files. Update when it's quiet.
- **Recordings:** use S3, or a volume for `/recordings`.
- **CPU:** about 0.05 core per person with camera in small meetings, [more in big ones](scaling.md#what-fills-up-first). Recording adds next to nothing during the call. Making the video
  afterwards takes about two cores for a sixth of its length, and a live stream about 0.5 core all the time. See
  the [measurements](../README.md#what-it-costs-to-run).
- **Watch it** with `/healthz`, `/metrics` and [`/v1/status`](api.md#status).
