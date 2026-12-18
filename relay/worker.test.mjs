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
