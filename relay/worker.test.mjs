import test from "node:test"
import assert from "node:assert/strict"
import worker, { Room } from "./worker.ts"

const randomId = () => crypto.randomUUID().replaceAll("-", "")
const now = () => Math.floor(Date.now() / 1000)

test("only verified upgrades reach the configured DO; client headers stay outside", async () => {
  const key = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"])
  const enc = value => Buffer.from(value).toString("base64url")
  const room = randomId()
  const host = "relay.probe.invalid"
  const calls = []
  const env = {
    RELAY_HOST: host, ROOM_ID: room, VERIFY_KEY: enc(await crypto.subtle.exportKey("raw", key.publicKey)),
    ROOM: {
      idFromName(name) { calls.push(name); return name },
      get(name) {
        assert.equal(name, room)
        return { fetch(_url, init) {
          assert.deepEqual(Object.keys(init.headers).sort(), ["Upgrade", "X-Route"])
          assert.equal(JSON.parse(init.headers["X-Route"]).room, room)
          return new Response()
        } }
      }
    }
  }
  async function ticket(role) {
    const body = JSON.stringify({ v: 2, aud: host, room, role, jti: randomId(), iat: now(),
      exp: now() + 30, generation: role === "desktop" ? 1 : 0 })
    const input = enc('{"alg":"ES256","typ":"JWT"}') + "." + enc(body)
    const sig = await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, key.privateKey, Buffer.from(input))
    return input + "." + enc(sig)
  }
  const request = (token, suffix = "") => worker.fetch(new Request("https://" + host + "/relay/v2" + suffix, {
    headers: { Upgrade: "websocket", Authorization: "Bearer " + token, Cookie: "synthetic", "X-Route": "forged" }
  }), env)
  const desktop = await ticket("desktop")
  assert.equal((await request("bad")).status, 401)
  assert.equal((await request(await ticket("unknown"))).status, 401)
  assert.equal((await request(desktop, "?x")).status, 400)
  assert.equal((await request(desktop.replace(/^[^.]+/, enc('{"alg":"none"}')))).status, 401)
  assert.deepEqual(calls, [])
  for (const token of [desktop, await ticket("device"), await ticket("candidate")])
    assert.equal((await request(token)).status, 200)
  assert.deepEqual(calls, [room, room, room])
})

// Recreate Room between events. Its only inputs are the platform's live sockets
// and structured-cloned attachments. Storage access here would fail the test.
function socket(initial) {
  let attachment = initial
  return {
    readyState: 1, sent: [],
    deserializeAttachment() { return structuredClone(attachment) },
    serializeAttachment(value) { attachment = structuredClone(value) },
    send(data) { this.sent.push(data) },
    close() { this.readyState = 3 }
  }
}
function peers(expires = now() + 60) {
  const route = { route_id: randomId(), expires }
  const desk = socket({ role: "desktop", generation: 5, slots: { device: route } })
  const phone = socket({ role: "device", generation: 5, channel: randomId(), ...route })
  const frame = Buffer.alloc(42)
  frame.set([2, 4])
  frame.set(Buffer.from(phone.deserializeAttachment().channel, "hex"), 2)
  frame.writeUInt32BE(20, 18)
  frame.write("HPR2", 22)
  crypto.getRandomValues(frame.subarray(26))
  const wake = () => new Room({ getWebSockets: () => [phone, desk] })
  return { desk, phone, frame, wake }
}

test("reconstructed Room forwards in both directions, without attaching messages", () => {
  const { desk, phone, frame, wake } = peers()
  const before = [desk, phone].map(ws => ws.deserializeAttachment())
  wake().webSocketMessage(phone, frame.buffer)
  assert.deepEqual(desk.sent, [frame.buffer])
  wake().webSocketMessage(desk, desk.sent.shift())
  assert.deepEqual(phone.sent, [frame.buffer])
  for (const [index, ws] of [desk, phone].entries()) {
    const { count, second, ...attachment } = ws.deserializeAttachment()
    assert.equal(count, 1)
    assert.deepEqual(attachment, before[index])
  }
})

test("expiry, stale generation and desktop loss block delivery on wake", () => {
  for (const event of ["expired", "stale", "offline"]) {
    const { desk, phone, frame, wake } = peers(event === "expired" ? now() : now() + 30)
    if (event === "stale") phone.serializeAttachment({ ...phone.deserializeAttachment(), generation: 4 })
    if (event === "offline") desk.close()
    wake().webSocketMessage(phone, frame.buffer)
    assert.equal(phone.readyState, 3)
    assert.deepEqual(desk.sent, [])
    if (event === "expired") assert.deepEqual(desk.deserializeAttachment().slots, {})
  }
})

test("reject non-probes, forged registration, incorrect sizes and version", () => {
  for (const bad of [f => "text", f => f.fill(0, 22).buffer, f => f.fill(1, 1, 2).buffer,
      f => f.fill(3, 0, 1).buffer, f => f.buffer.slice(0, 41), () => new ArrayBuffer(1047)]) {
    const { desk, phone, frame, wake } = peers()
    wake().webSocketMessage(phone, bad(frame))
    assert.equal(phone.readyState, 3)
    assert.deepEqual(desk.sent, [])
  }
})

test("retrying a snapshot preserves the old device until activation and revokes its channel before ACK", () => {
  const { desk, phone } = peers()
  const device = desk.deserializeAttachment().slots.device
  const candidate = { route_id: randomId(), expires: now() + 90 }
  const activating = { route_id: randomId(), expires: now() + 86400, until: now() + 120 }
  const next = socket({ role: "candidate", generation: 5, channel: randomId(), ...candidate })
  next.readyState = 0
  const wake = () => new Room({ getWebSockets: () => [desk, phone, next] })
  function register(revision, slots) {
    const body = Buffer.from(JSON.stringify({ generation: 5, revision, ...slots }))
    const bytes = new Uint8Array(22 + body.length)
    bytes.set([2, 1])
    bytes[17] = 3
    new DataView(bytes.buffer).setUint32(18, body.length)
    bytes.set(body, 22)
    wake().webSocketMessage(desk, bytes.buffer)
    bytes[1] = 3
    assert.deepEqual(desk.sent.shift(), bytes)
  }
  register(1, { candidate, device })
  next.readyState = 1
  for (let retry = 0; retry < 2; retry++) {
    register(2, { activating, device })
    assert.equal(phone.readyState, 1)
    assert.equal(next.deserializeAttachment().role, "activating")
    assert.equal(next.deserializeAttachment().route_id, activating.route_id)
    assert.equal(next.readyState, 1)
  }
  const promoted = { route_id: activating.route_id, expires: activating.expires }
  const send = desk.send.bind(desk)
  desk.send = data => { assert.equal(phone.readyState, 3); send(data) }
  for (let retry = 0; retry < 2; retry++) {
    register(3, { device: promoted })
    assert.equal(next.deserializeAttachment().role, "device")
    assert.equal(next.readyState, 1)
  }
  assert.equal(wake().fetch({ headers: { get: () => JSON.stringify({
    role: "device", jti: device.route_id, exp: device.expires, generation: 0
  }) } }).status, 403)
  register(4, {})
  assert.equal(next.readyState, 3)
  assert.deepEqual(desk.deserializeAttachment().slots, {})
})

test("only a timely desktop approval can move a scan channel across its cutoff", () => {
  const cutoff = now() - 2
  const candidate = { route_id: randomId(), expires: cutoff }
  for (const action of ["timely", "late", "none", "phone"]) {
    const desk = socket({ role: "desktop", generation: 5, revision: 1, slots: { candidate } })
    const channel = randomId()
    const phone = socket({ role: "candidate", generation: 5, channel, ...candidate })
    const wake = () => new Room({ getWebSockets: () => [desk, phone] })
    const activating = { route_id: randomId(), expires: cutoff + 86400,
      until: cutoff + (action === "late" ? 120 : 119) }
    const body = Buffer.from(JSON.stringify({ generation: 5, revision: 2,
      activating: action === "none" ? undefined : activating }))
    const register = new Uint8Array(22 + body.length)
    register.set([2, 1])
    register[17] = 3
    new DataView(register.buffer).setUint32(18, body.length)
    register.set(body, 22)
    wake().webSocketMessage(action === "phone" ? phone : desk, register.buffer)
    const data = new Uint8Array(23)
    data.set([2, 4])
    data.set(Buffer.from(channel, "hex"), 2)
    data[21] = 1
    wake().webSocketMessage(desk, data.buffer)
    assert.equal(desk.readyState, 1)
    assert.equal(desk.sent.length, action === "phone" ? 0 : 1)
    assert.equal(phone.sent.length, action === "timely" ? 1 : 0)
    assert.equal(phone.readyState, action === "timely" ? 1 : 3)
    assert.equal(desk.deserializeAttachment().slots.candidate, undefined)
  }
})
