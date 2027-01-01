import test from "node:test"
import assert from "node:assert/strict"
import worker, { Room } from "./worker.ts"

const randomId = () => crypto.randomUUID().replaceAll("-", "")
const now = () => Math.floor(Date.now() / 1000)

test("only verified upgrades reach the configured DO; client headers stay outside", async t => {
  const key = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"])
  const enc = value => Buffer.from(value).toString("base64url")
  const room = randomId()
  const host = "relay.probe.invalid"
  const calls = []
  let forwarded
  const env = {
    RELAY_HOST: host, ROOM_ID: room, VERIFY_KEY: enc(await crypto.subtle.exportKey("raw", key.publicKey)),
    ROOM: {
      idFromName(name) { calls.push(name); return name },
      get(name) {
        assert.equal(name, room)
        return { fetch(_url, init) {
          assert.deepEqual(Object.keys(init.headers).sort(), ["Upgrade", "X-Route"])
          forwarded = JSON.parse(init.headers["X-Route"])
          assert.equal(forwarded.room, room)
          return new Response()
        } }
      }
    }
  }
  async function ticket(role, iat = now(), ttl = 30) {
    const body = JSON.stringify({ v: 2, aud: host, room, role, jti: randomId(), iat,
      exp: iat + ttl, generation: role === "desktop" ? 1 : 0 })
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

  await t.test("only a signed device upgrade can pass a well-formed previous channel", async () => {
    const old = randomId()
    for (const [role, value] of [["device",old],["device","bad"],["candidate",old],["desktop",old]]) {
      const response = await worker.fetch(new Request("https://"+host+"/relay/v2", {headers:{
        Upgrade:"websocket", Authorization:"Bearer "+await ticket(role), "Relay-Previous-Channel":value
      }}),env)
      assert.equal(response.status,200)
      assert.equal(forwarded.previous, role==="device" && value===old ? old : undefined)
    }
  })

  await t.test("bounded early iat costs no Upgrade time and never extends expiry or signed TTL", async t => {
    calls.length = 0
    let clock = now() * 1000 + 250
    t.mock.method(Date, "now", () => clock)
    for (const [role, ttl] of [["desktop", 60], ["candidate", 120], ["device", 90 * 86400]]) {
      const early = await ticket(role, now() + 15, ttl)
      assert.equal((await request(early)).status, 200)
      for (const [offset, life] of [[16, ttl], [5, ttl + 1], [5, 0], [5, -1], [-ttl, ttl]]) {
        assert.equal((await request(await ticket(role, now() + offset, life))).status, 401)
      }
      clock += (ttl + 15) * 1000
      assert.equal((await request(early)).status, 401)
    }
    assert.equal((await request(await ticket("unknown", now() + 5, 0))).status, 401)
    assert.deepEqual(calls, [room, room, room])
  })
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

test("future control kinds consume budget without forwarding or closing the route", () => {
  const { desk, phone, frame, wake } = peers()
  for (const sender of [desk, phone]) {
    const extension = frame.buffer.slice(0)
    new Uint8Array(extension)[1] = 7
    wake().webSocketMessage(sender, extension)
    assert.equal(sender.readyState, 1)
    assert.equal(sender.deserializeAttachment().count, 1)
    assert.deepEqual(desk.sent, [])
    assert.deepEqual(phone.sent, [])
  }
  wake().webSocketMessage(phone, frame.buffer)
  assert.deepEqual(desk.sent, [frame.buffer])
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

for (const skew of [0, 6, 15]) test(`snapshot retry at +${skew}s keeps old device until activation and revokes it before ACK`, t => {
  const clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const { desk, phone } = peers()
  const device = desk.deserializeAttachment().slots.device
  const candidate = { route_id: randomId(), expires: now() + 120 + skew }
  const activating = { route_id: randomId(), expires: now() + 90 * 86400 + skew, until: now() + 120 + skew }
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

test("snapshot skew does not admit stale generations, expired or excessive windows", t => {
  const clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const route_id = randomId()
  const candidate = { route_id, expires: now() + 125 }
  for (const slots of [
    { generation: 4, candidate },
    { candidate: { route_id, expires: now() } },
    { candidate: { route_id, expires: now() + 136 } },
    { activating: { route_id, expires: now() + 86400, until: now() + 136 } },
    { activating: { route_id, expires: now() + 86400, until: now() } },
    { device: { route_id, expires: now() + 90 * 86400 + 16 } },
  ]) {
    const { desk, wake } = peers()
    const body = Buffer.from(JSON.stringify({ generation: 5, revision: 1, ...slots }))
    const bytes = new Uint8Array(22 + body.length)
    bytes.set([2, 1])
    bytes[17] = 3
    new DataView(bytes.buffer).setUint32(18, body.length)
    bytes.set(body, 22)
    wake().webSocketMessage(desk, bytes.buffer)
    assert.equal(desk.readyState, 3)
    assert.deepEqual(desk.sent, [])
  }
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

test("multi-device slots coexist without eviction and revoke independently", t => {
  const clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const dev1 = { route_id: randomId(), expires: now() + 86400 }
  const dev2 = { route_id: randomId(), expires: now() + 86400 }
  const desk = socket({ role: "desktop", generation: 5, revision: 1, slots: { device: dev1 } })
  const phone1 = socket({ role: "device", generation: 5, channel: randomId(), ...dev1 })
  const candidate = { route_id: randomId(), expires: now() + 120 }
  const activating = { route_id: dev2.route_id, expires: dev2.expires, until: now() + 120 }
  const phone2 = socket({ role: "candidate", generation: 5, channel: randomId(), ...candidate })
  phone2.readyState = 0
  const sockets = [desk, phone1, phone2]
  const wake = () => new Room({
    getWebSockets: () => sockets,
    acceptWebSocket: ws => sockets.push(ws),
  })
  function register(revision, slots) {
    const body = Buffer.from(JSON.stringify({ generation: 5, revision, ...slots }))
    assert.ok(body.length + 22 <= 1024)
    const bytes = new Uint8Array(22 + body.length)
    bytes.set([2, 1])
    bytes[17] = 3
    new DataView(bytes.buffer).setUint32(18, body.length)
    bytes.set(body, 22)
    wake().webSocketMessage(desk, bytes.buffer)
    bytes[1] = 3
    assert.deepEqual(desk.sent.shift(), bytes)
  }
  const makeData = (channel, payload) => {
    const body = Buffer.from(payload)
    const buf = new Uint8Array(22 + body.length)
    buf.set([2, 4])
    buf.set(Buffer.from(channel, "hex"), 2)
    new DataView(buf.buffer).setUint32(18, body.length)
    buf.set(body, 22)
    return buf.buffer
  }

  // Pair and promote second phone while first stays online.
  register(2, { candidate, device: dev1 })
  phone2.readyState = 1
  register(3, { activating, device: dev1 })
  assert.equal(phone1.readyState, 1)
  assert.equal(phone2.readyState, 1)
  assert.equal(phone2.deserializeAttachment().role, "activating")
  register(4, { devices: [dev1, dev2] })
  assert.equal(phone1.readyState, 1)
  assert.equal(phone2.readyState, 1)
  assert.equal(phone2.deserializeAttachment().role, "device")

  // Both phones exchange independent frames simultaneously.
  const f1 = makeData(phone1.deserializeAttachment().channel, "real-phone")
  const f2 = makeData(phone2.deserializeAttachment().channel, "emulator")
  wake().webSocketMessage(phone1, f1)
  wake().webSocketMessage(phone2, f2)
  assert.deepEqual(desk.sent, [f1, f2])
  wake().webSocketMessage(desk, desk.sent.shift())
  wake().webSocketMessage(desk, desk.sent.shift())
  assert.deepEqual(phone1.sent, [f1])
  assert.deepEqual(phone2.sent, [f2])

  // Duplicate route_id still returns 409, while a third distinct device is admitted.
  assert.equal(wake().fetch({ headers: { get: () => JSON.stringify({
    role: "device", jti: dev1.route_id, exp: dev1.expires, generation: 0
  }) } }).status, 409)
  assert.equal(wake().fetch({ headers: { get: () => JSON.stringify({
    role: "device", jti: dev2.route_id, exp: dev2.expires, generation: 0
  }) } }).status, 409)

  const dev3 = { route_id: randomId(), expires: now() + 86400 }
  const devices = [dev1, dev2, dev3, ...Array.from({ length: 5 },
    () => ({ route_id: randomId(), expires: now() + 86400 }))]
  register(5, { candidate, devices })
  register(6, { activating: { ...activating, route_id: randomId() }, devices })
  register(7, { devices: devices.slice(0, 3) })
  connectDevice(wake(), dev3)
  const phone3 = sockets[3]
  assert.equal(phone3.deserializeAttachment().route_id, dev3.route_id)
  assert.equal(phone3.sent.shift()[1], 3)
  assert.equal(desk.sent.shift()[1], 2)
  register(8, { devices: [dev2, dev3] })
  assert.equal(phone3.readyState, 1)
  const f3 = makeData(phone3.deserializeAttachment().channel, "third")
  wake().webSocketMessage(phone3, f3)
  assert.deepEqual(desk.sent.shift(), f3)
  register(9, { device: dev2 })
  assert.equal(phone3.readyState, 3)
  assert.equal(phone1.readyState, 3)
  assert.equal(phone2.readyState, 1)
  assert.equal(wake().fetch({ headers: { get: () => JSON.stringify({
    role: "device", jti: dev1.route_id, exp: dev1.expires, generation: 0
  }) } }).status, 403)
  const f2After = makeData(phone2.deserializeAttachment().channel, "still-alive")
  wake().webSocketMessage(phone2, f2After)
  assert.deepEqual(desk.sent.shift(), f2After)
})

function connectDevice(room, route, previous) {
  // Node's Response does not support the Workers 101 upgrade extension.
  const response = globalThis.Response
  const pair = globalThis.WebSocketPair
  try {
    globalThis.WebSocketPair = class { 0 = socket(); 1 = socket() }
    globalThis.Response = class { constructor(_, options) { Object.assign(this, options) } }
    const result = room.fetch({ headers: { get: () => JSON.stringify({
      role: "device", jti: route.route_id, exp: route.expires, generation: 0, previous
    }) } })
    assert.equal(result.status, 101)
  } finally {
    globalThis.Response = response
    if (pair === undefined) delete globalThis.WebSocketPair
    else globalThis.WebSocketPair = pair
  }
}

test("switch routes immediately only with the current device channel, once", () => {
  const { desk, phone, frame } = peers(now() + 3600)
  const a = phone.deserializeAttachment()
  const b = { ...a, channel: randomId(), route_id: randomId(), second: now() }
  const other = socket(b)
  const sockets = [desk, phone, other]
  const room = new Room({getWebSockets: () => sockets, acceptWebSocket: ws => sockets.push(ws)})
  desk.serializeAttachment({role:"desktop", generation:5, revision:1, slots:{devices:[a,b].map(({route_id,expires})=>({route_id,expires}))}})
  const attempt = (previous, exp = a.expires) => room.fetch({headers:{get:()=>JSON.stringify({
    role:"device", jti:a.route_id, exp, generation:0, previous
  })}}).status
  room.webSocketMessage(phone, frame.buffer)
  assert.equal(attempt(b.channel),409)
  assert.equal(attempt(a.channel,a.expires-1),403)
  assert.equal(attempt(undefined),409)
  desk.sent.length=0
  connectDevice(room,a,a.channel)
  assert.deepEqual(desk.sent.map(f=>f[1]),[5,2])
  assert.equal(phone.readyState,3)
  assert.equal(other.readyState,1)
  assert.equal(attempt(a.channel),409)
  room.webSocketClose(phone,4000)
  assert.equal(sockets[3].readyState,1)
})

test("a verified reconnect replaces only its silent device channel after a network loss", t => {
  let clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const { desk, phone, frame } = peers(now() + 3600)
  const a = phone.deserializeAttachment()
  const b = { ...a, channel: randomId(), route_id: randomId(), second: now() - 120 }
  const other = socket(b)
  const sockets = [desk, phone, other]
  const wake = () => new Room({
    getWebSockets: () => sockets,
    acceptWebSocket: ws => sockets.push(ws),
  })
  desk.serializeAttachment({ role: "desktop", generation: 5, revision: 1,
    slots: { devices: [a, b].map(({ route_id, expires }) => ({ route_id, expires })) } })
  const attempt = (exp = a.expires) => wake().fetch({ headers: { get: () => JSON.stringify({
    role: "device", jti: a.route_id, exp, generation: 0
  }) } }).status
  wake().webSocketMessage(phone, frame.buffer)
  clock += 23000
  assert.equal(attempt(), 409)
  wake().webSocketMessage(phone, frame.buffer)
  clock += 23000
  assert.equal(attempt(), 409)
  clock += 1000
  assert.equal(attempt(a.expires - 1), 403)
  assert.equal(phone.readyState, 1)
  desk.sent.length = 0
  connectDevice(wake(), a)
  assert.equal(phone.readyState, 3)
  assert.equal(other.readyState, 1)
  assert.equal(desk.readyState, 1)
  assert.deepEqual(desk.sent.map(f => f[1]), [5, 2])
  assert.equal(Buffer.from(desk.sent[0].subarray(2, 18)).toString("hex"), a.channel)
  const replacement = sockets[3].deserializeAttachment()
  assert.notEqual(replacement.channel, a.channel)
  assert.equal(attempt(), 409)
  wake().webSocketClose(phone, 4000)
  wake().webSocketError(phone)
  assert.equal(desk.sent.length, 2)
  frame.set(Buffer.from(replacement.channel, "hex"), 2)
  wake().webSocketMessage(sockets[3], frame.buffer)
  assert.equal(desk.sent[2], frame.buffer)
})

test("failed downlink closes only its phone once and permits reconnect", () => {
  const { desk, phone, frame } = peers()
  const a = phone.deserializeAttachment()
  const b = { ...a, channel: randomId(), route_id: randomId() }
  const other = socket(b)
  const sockets = [desk, phone, other]
  const wake = () => new Room({
    getWebSockets: () => sockets,
    acceptWebSocket: ws => sockets.push(ws),
  })
  desk.serializeAttachment({ role: "desktop", generation: 5, revision: 1,
    slots: { devices: [a, b].map(({ route_id, expires }) => ({ route_id, expires })) } })
  phone.send = () => { throw Error("failed downlink") }
  wake().webSocketMessage(desk, frame.buffer)
  assert.equal(desk.readyState, 1)
  assert.equal(phone.readyState, 3)
  assert.equal(other.readyState, 1)
  const close = desk.sent.shift()
  assert.equal(close[1], 5)
  assert.equal(Buffer.from(close.subarray(2, 18)).toString("hex"), a.channel)
  wake().webSocketError(phone)
  wake().webSocketClose(phone, 4000)
  assert.deepEqual(desk.sent, [])
  frame.set(Buffer.from(b.channel, "hex"), 2)
  wake().webSocketMessage(other, frame.buffer)
  assert.deepEqual(desk.sent.shift(), frame.buffer)
  wake().webSocketMessage(desk, frame.buffer)
  assert.deepEqual(other.sent, [frame.buffer])
  connectDevice(wake(), a)
  const replacement = sockets[3].deserializeAttachment()
  assert.equal(replacement.route_id, a.route_id)
  assert.notEqual(replacement.channel, a.channel)
  frame.set(Buffer.from(replacement.channel, "hex"), 2)
  wake().webSocketMessage(desk, frame.buffer)
  assert.deepEqual(sockets[3].sent[1], frame.buffer)
})

test("room immediately closes only the offending phone channel once", t => {
  const clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  for (const reason of ["LIMITED", "UNAUTHORIZED"]) {
    const { desk, phone, frame } = peers()
    const a = phone.deserializeAttachment()
    const other = socket({ ...a, channel: randomId(), route_id: randomId() })
    desk.serializeAttachment({ role: "desktop", generation: 5, revision: 1,
      slots: { devices: [a, other.deserializeAttachment()] } })
    const wake = () => new Room({ getWebSockets: () => [desk, phone, other] })
    if (reason === "LIMITED") phone.serializeAttachment({ ...a, count: 32, second: now() })
    wake().webSocketMessage(phone, reason === "LIMITED" ? frame.buffer : "invalid")
    assert.equal(phone.readyState, 3)
    assert.equal(other.readyState, 1)
    const close = desk.sent.shift()
    assert.equal(close[1], 5)
    assert.equal(Buffer.from(close.subarray(2, 18)).toString("hex"), a.channel)
    wake().webSocketClose(phone, 4000)
    assert.deepEqual(desk.sent, [])
  }
})

test("multi-device snapshot rejects mixed device/devices, duplicates, empty and overflow", t => {
  const clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const mk = () => ({ route_id: randomId(), expires: now() + 86400 })
  const dup = mk()
  for (const slots of [
    { device: mk(), devices: [mk()] },
    { devices: [] },
    { devices: [dup, dup] },
    { candidate: { route_id: dup.route_id, expires: now() + 120 }, devices: [dup] },
    { devices: Array.from({ length: 9 }, mk) },
  ]) {
    const { desk, wake } = peers()
    const body = Buffer.from(JSON.stringify({ generation: 5, revision: 1, ...slots }))
    const bytes = new Uint8Array(22 + body.length)
    bytes.set([2, 1])
    bytes[17] = 3
    new DataView(bytes.buffer).setUint32(18, body.length)
    bytes.set(body, 22)
    wake().webSocketMessage(desk, bytes.buffer)
    assert.equal(desk.readyState, 3)
    assert.deepEqual(desk.sent, [])
  }
})

test("expiry in multi-device slots closes only the expired phone", t => {
  let clock = Date.now()
  t.mock.method(Date, "now", () => clock)
  const shortLived = { route_id: randomId(), expires: now() + 10 }
  const longLived = { route_id: randomId(), expires: now() + 3600 }
  const desk = socket({ role: "desktop", generation: 5, revision: 1, slots: { devices: [shortLived, longLived] } })
  const p1 = socket({ role: "device", generation: 5, channel: randomId(), ...shortLived })
  const p2 = socket({ role: "device", generation: 5, channel: randomId(), ...longLived })
  const wake = () => new Room({ getWebSockets: () => [desk, p1, p2] })
  clock += 15 * 1000
  const data = new Uint8Array(25)
  data.set([2, 4])
  data.set(Buffer.from(p2.deserializeAttachment().channel, "hex"), 2)
  new DataView(data.buffer).setUint32(18, 3)
  data.set(Buffer.from("ok!"), 22)
  wake().webSocketMessage(p2, data.buffer)
  assert.equal(p1.readyState, 3)
  assert.equal(p2.readyState, 1)
  assert.deepEqual(desk.sent, [data.buffer])
  assert.deepEqual(desk.deserializeAttachment().slots.devices, [longLived])
})
