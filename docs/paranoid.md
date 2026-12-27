# Paranoid mode

The agent opens film files that you did not make and talks to a hub that you do not run. If somebody finds a fault in it, they get what the agent can reach. In the normal setup that includes the Docker host and your home network. Paranoid mode takes this away.

| | Setup A: relay | Setup B: VPN container only |
| --- | --- | --- |
| The agent can reach | only the relay | the VPN |
| The hub sees | your home address, or the VPN's with [gluetun](#a-with-a-vpn) | the VPN's address |
| You need | Docker 28 or later | a VPN that [gluetun](https://github.com/passteque/gluetun) supports |

Use setup A if you can. It is stronger, also with a VPN.

**It does not protect** your films from the hub: every listed file can still be downloaded in full. A fault in the agent could still read all films and use your token, but only towards the hub. A fault in the Linux kernel or in Docker breaks every container. In setup A the relay still has the normal network. It is small, has no token and no films, and does not look into what it passes on.

## Setup A: relay

The agent sits in a network without a way out: no route, no Docker host, and Docker's name server answers only for containers. A second container, the relay, passes its connections on to the hub and to nothing else.

1. Check that `docker version` shows an Engine of 28 or later. Older versions ignore the important option without a message.
2. Add this line to `.env`:

   ```sh
   COMPOSE_FILE=compose.yaml:compose.paranoid.yaml
   ```

3. Start it and [check it](#check-it):

   ```sh
   docker compose up -d
   docker compose exec kino-donor /kino-donor check-isolation
   ```

Do you use your own image or your own `HUB_URL`? Then change it for both services, `kino-donor` and `relay`.

### A with a VPN

The relay uses the network of gluetun. The agent stays isolated, and the hub sees the VPN's address.

Gluetun also offers a name server and a control server to all containers in its networks. First save these lines as `post-rules.txt`, so that the agent reaches only the relay. The last number is the port of the hub:

<!-- rules A -->
```text
iptables -I INPUT -i eth+ -j DROP
iptables -I INPUT -i eth+ -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
iptables -I INPUT -i eth+ -p tcp --dport 443 -j ACCEPT
```

Then save this as `compose.vpn.yaml`, with the settings of your provider from the [gluetun wiki](https://github.com/qdm12/gluetun-wiki):

<!-- setup A with gluetun -->
```yaml
services:
  gluetun:
    image: qmcgaw/gluetun:v3.41.4@sha256:b395fc6795b153dbbbee49e30a44b3684dc111e924d4ccdf0b48d9c42a40a3f6
    restart: unless-stopped
    cap_add: [NET_ADMIN]
    devices: [/dev/net/tun]
    environment:
      VPN_SERVICE_PROVIDER: "your provider"
    volumes:
      - type: bind
        source: ./post-rules.txt
        target: /iptables/post-rules.txt
        read_only: true
        bind:
          create_host_path: false
    networks: [default, isolated]
  relay:
    network_mode: service:gluetun
    networks: !reset []
    depends_on:
      gluetun:
        condition: service_healthy
  kino-donor:
    environment:
      HUB_RELAY: gluetun
```

Write `COMPOSE_FILE=compose.yaml:compose.paranoid.yaml:compose.vpn.yaml` into `.env` and run `docker compose up -d`.

The check of the agent does not see the VPN. Check the relay too: `docker compose exec relay /kino-donor check-isolation` must say that the way to the hub is the VPN. Its `WARNING` about the Docker host is normal there.

## Setup B: VPN container only

The agent uses the network of gluetun directly. Its weakness: gluetun lets everything in its network talk to the networks that it is attached to. So the agent could reach the Docker host at its address in that network, and all other containers there. To close this, first save these lines as `post-rules.txt`:

<!-- rules B -->
```text
iptables -I OUTPUT -o eth+ -d 10.0.0.0/8 -j DROP
iptables -I OUTPUT -o eth+ -d 172.16.0.0/12 -j DROP
iptables -I OUTPUT -o eth+ -d 192.168.0.0/16 -j DROP
```

They are for Docker networks with the usual IPv4 addresses. `check-isolation` then says that the Docker host does not answer. Setup B needs a Docker network without IPv6, which is the default of Docker. With IPv6 in the network and a VPN without it, `check-isolation` fails.

Then save this as `compose.vpn.yaml`, with the settings of your provider:

<!-- setup B -->
```yaml
services:
  gluetun:
    image: qmcgaw/gluetun:v3.41.4@sha256:b395fc6795b153dbbbee49e30a44b3684dc111e924d4ccdf0b48d9c42a40a3f6
    restart: unless-stopped
    cap_add: [NET_ADMIN]
    devices: [/dev/net/tun]
    environment:
      VPN_SERVICE_PROVIDER: "your provider"
    volumes:
      - type: bind
        source: ./post-rules.txt
        target: /iptables/post-rules.txt
        read_only: true
        bind:
          create_host_path: false
  kino-donor:
    network_mode: service:gluetun
    depends_on:
      gluetun:
        condition: service_healthy
    environment:
      PARANOID_MODE: "true"
```

Write `COMPOSE_FILE=compose.yaml:compose.vpn.yaml` into `.env` and run `docker compose up -d`.

## Databases and webhooks

The agent can [find new films faster](settings.md#find-new-films-faster) in paranoid mode too. Both ways weaken it a little, and `check-isolation` gives a `WARNING` for each.

**A database is the better way.** It is a file and needs no network. But it can contain password hashes and access tokens, and a fault in the agent could read them.

**With a [webhook](settings.md#webhooks)** the media server and the agent must be in the same Docker network. Docker publishes no port for the isolated network.

In setup A the agent can then reach the server, and through a fault in the server all that the server can reach, for example your home network. If you still want it, connect the server to the isolated network in its own compose file. `docker network ls` shows the name of the network:

<!-- webhook in setup A -->
```yaml
services:
  jellyfin:
    networks: [default, kino-donor]
networks:
  kino-donor:
    external: true
    name: kino-donor_isolated
```

The address for the server is `http://kino-donor:8099/webhook/<password>`, as usual.

In setup B the server must be in a network of gluetun, and the address is `http://gluetun:8099/webhook/<password>`. The rules above also stop the answers to the server. Add this as the last line of `post-rules.txt`:

<!-- rules B for webhooks -->
```text
iptables -I OUTPUT -o eth+ -m conntrack --ctstate ESTABLISHED -j ACCEPT
```

It lets only answers out. The agent still cannot open a connection to the server.

## About gluetun

- Make `post-rules.txt` before the first start. Without it, gluetun does not start. After a change to it, run `docker compose up -d --force-recreate`.
- Do not set `FIREWALL_OUTBOUND_SUBNETS`. It opens a way past the VPN, for example to your home network. `check-isolation` then fails, or gives a `WARNING` if it is only one single address.
- Connect it only to normal Docker networks, not to one of the kind macvlan or ipvlan. Those lead directly to your home network.
- It needs `NET_ADMIN` and `/dev/net/tun`, which are strong rights. The agent and the relay do not get them.
- When the VPN is down, nothing goes out. The agent is offline and comes back by itself.
- When the gluetun container is replaced, for example by an update, the containers that use its network lose it. Run `docker compose up -d` again.

## Check it

`check-isolation` prints one line for each check: `OK`, `WARNING` or `FAIL`, with what to do. It does not use your token and sends nothing to the hub. In setup B it only opens connections to it.

With `PARANOID_MODE=true` the agent makes the same checks before it contacts the hub, and checks the network again every 30 seconds. After a `FAIL` it writes the line to the log, stops all streams and ends with exit code 1. A new `WARNING` is written to the log each time it appears. At the start it waits up to a minute for the VPN. Docker starts a container that ended again; it sends nothing to the hub until the check passes. While the agent is paused or a limit keeps it offline, the check opens no connection to the hub, except once when the agent starts.

| It checks | How |
| --- | --- |
| The process | Not root, no capabilities, no new rights, seccomp on, no `pid: host` and no `ipc: host`. |
| The files | The root file system, films and databases are read-only, there is no socket of Docker, Podman or containerd, and Landlock limits the files. |
| Setup A | No route leaves the network. The first and the last address of the network, where Docker puts the host, do not answer. If a container has one of them, there is a `WARNING`, or a `FAIL` if its name or the name of the agent is longer than 63 characters. |
| Setup B | The way to every address of the hub is a VPN interface. No route leads past it to another network. The hub does not answer through any other interface. |

A database and a webhook port give a `WARNING`, see [above](#databases-and-webhooks). Without Linux 6.7 there is a `WARNING` too, because Landlock then does not limit the TCP ports. In setup A the network itself does.

Setup B has three more:

- A route past the VPN to one single address. OpenVPN needs one to its server. Compare the address: it could also be a device in your home.
- A network that the VPN container is connected to through macvlan or ipvlan, for example your home network.
- The hub does not answer through the VPN. The check then cannot tell a closed way from a hub that is down. The next check decides.

What it cannot see:

- Other containers in the same network at any other address, and a Docker host at another address, which you get with your own `gateway` or `ip_range`.
- Whether the address in `HUB_RELAY` really is the relay.
- `pid: host` and `ipc: host` when Docker itself runs in a container, for example in LXC. They then mean that container.
- What the relay and gluetun do with the traffic, and what else gluetun offers in the network of the agent.
- A change that comes and goes between two checks.
- A socket of a container engine with another name, or deeper in a mounted folder than `run/podman/podman.sock`.
- In setup B, what the firewall of the VPN container lets through without a route of its own, and a way past the VPN that is only for a small network and made by a routing rule.
- In setup B, a home network that the VPN container is connected to in another way than macvlan or ipvlan, such as a VLAN interface.
- In setup B, whether the VPN interface leads to the provider that you want.

If the VPN container has no kill switch, the last check of setup B opens a connection to the hub past the VPN. The hub then sees your home address.

## Other ways

These are not tested with this agent.

- **Rootless Docker.** A break-out from a container then gets a normal user, not root.
- **gVisor.** It puts its own kernel between the agent and Linux. `PARANOID_MODE` needs Landlock and may not start there.
- **An own virtual machine or an own VLAN.** The strongest separation. The rules of your router then decide what the machine can reach.
