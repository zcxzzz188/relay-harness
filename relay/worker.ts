// The room sees signed routes, never the contents of the inner TLS stream.
interface Env {
  ROOM: DurableObjectNamespace
  ROOM_ID: string
  RELAY_HOST: string
  VERIFY_KEY: string
}
type Slot = "candidate" | "activating" | "device"
type Ticket = {
  v: number, aud: string, room: string, role: "desktop" | Slot,
  jti: string, iat: number, exp: number, generation: number
}
type Route = { route_id: string, expires: number, until?: number }
type Slots = { candidate?: Route, activating?: Route, device?: Route, devices?: Route[] }
type Connection = { generation: number, second?: number, count?: number }
type Desktop = Connection & { role: "desktop", slots: Slots, revision?: number }
type Phone = Connection & Route & { role: Slot, channel: string, departed?: boolean }
type Attachment = Desktop | Phone

const MAX_DEVICES = 8
// The foreground phone refreshes at least every 15s. A lost network can
// leave the proxy's WebSocket open long after the phone has disconnected.
// Leave room for a missed foreground tick and scheduling jitter. This is
// checked only on a competing authenticated request, never an idle eviction.
const DEVICE_IDLE_SECONDS = 24
const activeDevices = (slots: Slots): Route[] => slots.devices ?? (slots.device ? [slots.device] : [])

const utf8 = new TextEncoder()
const decode = new TextDecoder("utf-8", { fatal: true })
const id = (s: unknown) => typeof s === "string" && /^[0-9a-f]{32}$/.test(s)
const now = () => Math.floor(Date.now() / 1000)
// Older desktops backdate by only 5 s. Allow the same residual skew on
// signed issue times and registration bounds, never on expiration.
const CLOCK_SKEW = 15
const hex = (a: Uint8Array) => Array.from(a, n => n.toString(16).padStart(2, "0")).join("")
const deny = (status: number, reason = "UNAUTHORIZED") =>
  new Response(reason, { status, headers: { "Cache-Control": "no-store", "Relay-Error": reason } })

function unbase(s: string) {
  const bytes = atob(s.replace(/-/g, "+").replace(/_/g, "/"))
  if (btoa(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "") !== s) throw Error()
  return Uint8Array.from(bytes, c => c.charCodeAt(0))
}

async function verify(auth: string, env: Env): Promise<Ticket> {
  // Fixed protected header {"alg":"ES256","typ":"JWT"}. No token-selected keys.
  if (auth.length > 1024 || !auth.startsWith("Bearer ")) throw Error()
  const parts = auth.slice(7).split(".")
  if (parts.length !== 3 || parts[0] !== "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9") throw Error()
  const key = await crypto.subtle.importKey("raw", unbase(env.VERIFY_KEY),
    { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"])
  if (!await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, key,
    unbase(parts[2]), utf8.encode(parts[0] + "." + parts[1]))) throw Error()
  const body = decode.decode(unbase(parts[1]))
  const { v, aud, room, role, jti, iat, exp, generation } = JSON.parse(body)
  const claims = { v, aud, room, role, jti, iat, exp, generation }
  const ttl = role === "desktop" ? 60 : role === "candidate" ? 120 : role === "device" ? 90 * 86400 : 0
  const t = now()
  if (body !== JSON.stringify(claims) || v !== 2 || aud !== env.RELAY_HOST ||
      room !== env.ROOM_ID || !id(room) || !id(jti) || !Number.isSafeInteger(iat) ||
      !Number.isSafeInteger(exp) || iat > t + CLOCK_SKEW || exp <= Math.max(t, iat) || exp - iat > ttl ||
      !Number.isSafeInteger(generation) || (role === "desktop" ? generation < 1 : generation !== 0))
    throw Error()
  return claims
}

export default {
  async fetch(request: Request, env: Env) {
    if (!env.RELAY_HOST || request.method !== "GET" ||
        request.url !== "https://" + env.RELAY_HOST + "/relay/v2" ||
        request.headers.get("Upgrade")?.toLowerCase() !== "websocket") return deny(400)
    let ticket: Ticket
    try {
      ticket = await verify(request.headers.get("Authorization") ?? "", env)
    } catch {
      return deny(401)
    }
    // One configured room. Never forward client headers, cookies, extensions or the ticket.
    const room = env.ROOM.get(env.ROOM.idFromName(env.ROOM_ID))
    // The previous READY channel is random and scoped to this live socket.
    const previous = request.headers.get("Relay-Previous-Channel")
    const route = ticket.role === "device" && id(previous) ? { ...ticket, previous } : ticket
    return room.fetch("https://room.invalid/", {
      headers: { Upgrade: "websocket", "X-Route": JSON.stringify(route) }
    })
  }
}

const REGISTER = 1, OPEN = 2, READY = 3, DATA = 4, CLOSE = 5, ROUTE_ERROR = 6
// Registration and its ACK address a control slot. Live data channels are random.
const selectors = { candidate: "0".repeat(31) + "1", device: "0".repeat(31) + "2", snapshot: "0".repeat(31) + "3" }
function control(kind: number, channel: string, value: object) {
  const body = utf8.encode(JSON.stringify(value))
  const frame = new Uint8Array(22 + body.length)
  frame.set([2, kind])
  frame.set(channel.match(/../g)!.map(s => parseInt(s, 16)), 2)
  new DataView(frame.buffer).setUint32(18, body.length)
  frame.set(body, 22)
  return frame
}

function close(ws: WebSocket, reason = "CLOSED") {
  if (ws.readyState === 1) ws.close(4000, reason)
}

export class Room {
  private state: DurableObjectState
  constructor(state: DurableObjectState) {
    this.state = state
  }

  // Reconstruct on every event, including the first event after hibernation.
  private live(except?: WebSocket, registering?: WebSocket) {
    const peers = new Map<WebSocket, Attachment>()
    let desktop: WebSocket | undefined
    for (const ws of this.state.getWebSockets()) {
      if (ws === except || ws.readyState !== 1) continue
      const a: Attachment = ws.deserializeAttachment()
      if (a.role !== "desktop" && a.departed) continue
      if (a.role === "desktop") desktop = ws
      peers.set(ws, a)
    }
    const desk = desktop ? peers.get(desktop) as Desktop : undefined
    const t = now()
    // Only the current desktop may atomically move an existing channel to
    // the next stage. Its registration can arrive after the previous cutoff.
    // Never defer expiry for a phone, a new Upgrade or a DATA frame.
    const updating = desktop !== undefined && registering === desktop
    if (desk && desktop) {
      let changed = false
      for (const key of ["candidate", "activating", "device"] as const) {
        const route = desk.slots[key]
        if (route && (route.until ?? route.expires) <= t && !updating) {
          delete desk.slots[key]
          changed = true
        }
      }
      if (desk.slots.devices && !updating) {
        const kept = desk.slots.devices.filter(route => route.expires > t)
        if (kept.length !== desk.slots.devices.length) {
          if (kept.length > 0) desk.slots.devices = kept
          else delete desk.slots.devices
          changed = true
        }
      }
      if (changed) desktop.serializeAttachment(desk)
    }
    const liveDevices = desk ? activeDevices(desk.slots) : []
    const phones = new Map<WebSocket, Phone>()
    for (const [ws, a] of peers) {
      if (a.role === "desktop") continue
      const slot = a.role === "device"
        ? liveDevices.find(route => route.route_id === a.route_id)
        : desk?.slots[a.role]
      if (!desk || desk.generation !== a.generation || slot?.route_id !== a.route_id ||
          (!updating && a.expires <= t) || a.expires > slot.expires) {
        close(ws, desk ? "EXPIRED" : "DESKTOP_OFFLINE")
      } else {
        phones.set(ws, a)
      }
    }
    return { desktop, desk, phones }
  }

  fetch(request: Request) {
    const ticket: Ticket & { previous?: string } = JSON.parse(request.headers.get("X-Route")!)
    const { role, jti, exp, generation } = ticket
    if (exp <= now()) return deny(401, "EXPIRED")
    const { desktop, desk, phones } = this.live()
    let attachment: Attachment
    if (role === "desktop") {
      // Only a signed, strictly newer connection can take over. The sole durable
      // value is an integer replay fence, never tickets, slots, probes or commands.
      const kv = this.state.storage.kv
      if (generation <= (kv.get<number>("generation") ?? 0)) return deny(409)
      kv.put("generation", generation)
      if (desktop) close(desktop)
      for (const ws of phones.keys()) close(ws)
      attachment = { role, generation, slots: {} }
    } else {
      if (!desktop || !desk) return deny(503, "DESKTOP_OFFLINE")
      let key: Slot
      let slot: Route | undefined
      if (role === "device" && desk.slots.activating?.route_id === jti) {
        key = "activating"
        slot = desk.slots.activating
      } else if (role === "device") {
        key = "device"
        slot = activeDevices(desk.slots).find(route => route.route_id === jti)
      } else {
        key = role
        slot = desk.slots[role]
      }
      if (!slot || slot.route_id !== jti || exp !== slot.expires) return deny(403)
      for (const [peer, phone] of phones) {
        if (phone.role !== key) continue
        if (key !== "device") return deny(409)
        if (phone.route_id !== jti) continue
        // Only the holder of both the verified ticket and this socket's READY
        // channel can hand off immediately. Every replacement rotates the channel.
        if (!desk.revision || (ticket.previous !== phone.channel &&
            (phone.second === undefined || now() - phone.second < DEVICE_IDLE_SECONDS))) return deny(409)
        this.depart(peer, "CLOSED")
      }
      const channel = hex(crypto.getRandomValues(new Uint8Array(16)))
      attachment = { role: key, generation: desk.generation, channel, second: now(), ...slot }
      desktop.send(control(OPEN, channel, { generation: desk.generation, route_id: jti, expires: exp }))
    }
    const [client, server] = Object.values(new WebSocketPair())
    this.state.acceptWebSocket(server)
    server.serializeAttachment(attachment)
    if (attachment.role !== "desktop") server.send(control(READY, attachment.channel, {}))
    return new Response(null, { status: 101, webSocket: client })
  }

  webSocketMessage(ws: WebSocket, message: ArrayBuffer | string) {
    const snapshot = typeof message !== "string" && message.byteLength >= 22 &&
      new Uint8Array(message)[1] === REGISTER && hex(new Uint8Array(message, 2, 16)) === selectors.snapshot
    const { desktop, desk, phones } = this.live(undefined, snapshot ? ws : undefined)
    const a = ws === desktop ? desk : phones.get(ws)
    let downlink: WebSocket | undefined
    try {
      if (!desktop || !desk || !a || typeof message === "string" ||
          message.byteLength < 22 || message.byteLength > 22 + 16384) throw Error()
      const frame = new Uint8Array(message)
      if (frame[0] !== 2 || new DataView(message).getUint32(18) !== frame.length - 22) throw Error()
      const t = now()
      a.count = a.second === t ? (a.count ?? 0) + 1 : 1
      a.second = t
      if (a.count > 32) {
        this.depart(ws, "LIMITED")
        return
      }
      ws.serializeAttachment(a)
      const channel = hex(frame.subarray(2, 18))
      if (frame[1] !== DATA && frame.length > 22 + 1024) throw Error()
      // Count future control frames against the budget, but never route them.
      if (frame[1] > ROUTE_ERROR) return
      if (frame[1] === CLOSE && a.role === "desktop") {
        for (const [peer, p] of phones) if (p.channel === channel) close(peer)
        return
      }
      if (frame[1] === REGISTER && a.role === "desktop") {
        if (channel === selectors.snapshot) {
          // Whole-route snapshots are fenced by the desktop connection and revision.
          // A retry after a lost ACK must not transfer a second channel.
          const body = decode.decode(frame.subarray(22))
          const { generation, revision, candidate, activating, device, devices } = JSON.parse(body)
          if (device !== undefined && devices !== undefined) throw Error()
          const slots: Slots = {}
          const checkRoute = (value: unknown, kind: Slot): Route => {
            if (!value || typeof value !== "object" || Array.isArray(value)) throw Error()
            const { route_id, expires, until } = value as Route
            if (!id(route_id) || !Number.isSafeInteger(expires) || expires <= t ||
                expires - t > CLOCK_SKEW + (kind === "candidate" ? 120 : 90 * 86400) ||
                (kind === "activating" ? (!Number.isSafeInteger(until) || until <= t || until > t + 120 + CLOCK_SKEW ||
                  until > expires) : until !== undefined)) throw Error()
            return until === undefined ? { route_id, expires } : { route_id, expires, until }
          }
          if (candidate !== undefined) slots.candidate = checkRoute(candidate, "candidate")
          if (activating !== undefined) slots.activating = checkRoute(activating, "activating")
          if (device !== undefined) slots.device = checkRoute(device, "device")
          if (devices !== undefined) {
            if (!Array.isArray(devices) || devices.length === 0 || devices.length > MAX_DEVICES) throw Error()
            const seen = new Set<string>()
            slots.devices = devices.map(entry => {
              const route = checkRoute(entry, "device")
              if (seen.has(route.route_id)) throw Error()
              seen.add(route.route_id)
              return route
            })
          }
          const nextDevices = activeDevices(slots)
          const pendingRoute = (slots.candidate ?? slots.activating)?.route_id
          if (generation !== a.generation || !Number.isSafeInteger(revision) || revision <= 0 ||
              revision < (a.revision ?? 0) || (slots.candidate && slots.activating) ||
              (pendingRoute && nextDevices.some(route => route.route_id === pendingRoute)) ||
              body !== JSON.stringify({ generation, revision, ...slots }) ||
              (revision === a.revision && JSON.stringify(slots) !== JSON.stringify(a.slots))) throw Error()
          if (revision !== a.revision) {
            for (const [peer, p] of phones) {
              if (p.role === "candidate" && slots.activating && slots.activating.until! - 120 < p.expires) {
                peer.serializeAttachment({ ...p, role: "activating", ...slots.activating })
              } else if (p.role === "activating") {
                const promoted = nextDevices.find(route => route.route_id === p.route_id)
                if (promoted) peer.serializeAttachment({ ...p, role: "device", ...promoted, until: undefined })
              }
            }
            a.slots = slots
            a.revision = revision
            ws.serializeAttachment(a)
            this.live()
          }
          ws.send(control(READY, channel, { generation, revision, ...slots }))
          return
        }
        if (a.revision) throw Error()
        const role = channel === selectors.device ? "device" :
          channel === selectors.candidate ? "candidate" : null
        if (!role) throw Error()
        const body = decode.decode(frame.subarray(22))
        const { generation, route_id, expires } = JSON.parse(body)
        if (body !== JSON.stringify({ generation, route_id, expires }) || generation !== a.generation)
          throw Error()
        if (route_id === undefined && expires === undefined) {
          delete a.slots[role]
        } else {
          if (!id(route_id) || !Number.isSafeInteger(expires) || expires <= t ||
              expires - t > CLOCK_SKEW + (role === "candidate" ? 120 : 90 * 86400)) throw Error()
          a.slots[role] = { route_id, expires }
        }
        ws.serializeAttachment(a)
        this.live() // revoke replaced slots before ACK
        ws.send(control(READY, channel, { generation, route_id, expires }))
        return
      }
      if (frame[1] !== DATA || frame.length <= 22) throw Error()
      if (!desk.revision && (frame.length !== 42 || decode.decode(frame.subarray(22, 26)) !== "HPR2")) throw Error()
      if (a.role !== "desktop") {
        if (a.channel !== channel) throw Error()
        desktop.send(message)
      } else {
        for (const [phone, peer] of phones) {
          if (peer.channel !== channel) continue
          downlink = phone
          return phone.send(message)
        }
        // A phone may have left while its echo was in flight. Never queue the response.
      }
    } catch {
      // A failed downlink belongs to the destination, never the desktop sender.
      if (downlink) this.depart(downlink, "CLOSED")
      else if (a) this.depart(ws, "UNAUTHORIZED")
      else close(ws, "UNAUTHORIZED")
    }
  }

  webSocketClose(ws: WebSocket, code: number) {
    if (code !== 1006) ws.close()
    this.depart(ws)
  }

  webSocketError(ws: WebSocket) {
    this.depart(ws, "CLOSED")
  }

  private depart(ws: WebSocket, reason?: string) {
    const a: Attachment = ws.deserializeAttachment()
    // A server-initiated close may be followed by a delayed close/error event.
    if (a.role !== "desktop" && a.departed) return
    if (reason) {
      if (a.role !== "desktop") ws.serializeAttachment({ ...a, departed: true })
      close(ws, reason)
    }
    const { desktop, desk } = this.live(ws)
    if (a.role !== "desktop" && desk?.revision && a.generation === desk.generation)
      desktop?.send(control(CLOSE, a.channel, {}))
  }
}
