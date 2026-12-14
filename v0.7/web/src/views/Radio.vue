<!-- SPDX-License-Identifier: CPAL-1.0 -->
<script setup>
import { ref, reactive, computed, watch, onBeforeUnmount, onMounted, onActivated, onDeactivated } from 'vue'
import { useRouter } from 'vue-router'
import { api, session } from '../api.js'
import UiIcon from '../components/UiIcon.vue'
import ChannelBadge from '../components/ChannelBadge.vue'

const SIDES = ['L', 'R']
const router = useRouter()
const status = ref('idle') // idle | connecting | connected | reconnecting
/** 前回このページを閉じたとき接続していた（開き直したら「タップして再接続」を出す） */
const resumable = ref(loadPref('want', false))
const message = ref('')
const online = ref(0)
const maxConnections = ref(0)
const channels = ref([])
const lr = ref(loadPref('lr', false))
const talking = reactive({ side: null, state: 'off' }) // state: off | requesting | on
const cfg = reactive({ ice_servers: [], tts: false, tts_max_chars: 200, location: false, audio_transport: 'webrtc' })
/** 音声も WebSocket で運ぶ（UDP を使えない環境向け。v0.6.5） */
const wsAudio = () => cfg.audio_transport === 'websocket'
const voice = ref(null)
const ttsText = ref('')
const ttsSide = ref('L')
const ttsLog = ref([])
const panningOk = ref(true)
/** 位置情報: off | waiting | on | denied | unsupported */
const geo = ref('off')

/** 受聴口ごとの状態（pc 等の非リアクティブなものは legs に持つ） */
const sides = reactive({
  L: { channel: loadPref('chL', null), state: 'off', volume: 1 },
  R: { channel: loadPref('chR', null), state: 'off', volume: 1 },
})
const legs = { L: {}, R: {} }
const audioEls = { L: ref(null), R: ref(null) }
const audioElL = audioEls.L
const audioElR = audioEls.R

let ws = null
let micStream = null
let audioCtx = null
/** WebSocket で音声を運ぶとき: AudioWorklet の読み込みと、マイクを 16kHz μ-law にするノード */
let workletReady = null
let capture = null // { node, source, sink, stream }
let wakeLock = null
let pressed = null // 押している受聴口
let geoWatch = null
let lastGeo = null // 最後に送った位置 { lat, lon, t }
/** 利用者が「接続する」を押してから「切断する」を押すまで true（切れたら自動で再接続する） */
let want = false
let retryTimer = null
let retryCount = 0
let pingTimer = null
let pongTimer = null
const RETRY_DELAYS = [1000, 2000, 5000, 10000, 30000]
const PING_MS = 25000 // 途中の機器のアイドル切断を防ぎ、通信の途絶を検知する
const PONG_WAIT_MS = 10000

const activeSides = computed(() => (lr.value ? SIDES : ['L']))
/** スマホ幅（読み上げ欄を最初は閉じておく） */
const compactQuery = window.matchMedia('(max-width: 760px)')
const compact = ref(compactQuery.matches)
const onCompact = () => (compact.value = compactQuery.matches)
const channelById = (id) => channels.value.find((c) => c.id === id)

function loadPref(key, def) {
  try {
    const v = localStorage.getItem('macross.' + key)
    return v === null ? def : JSON.parse(v)
  } catch {
    return def
  }
}
function savePref(key, v) {
  try {
    localStorage.setItem('macross.' + key, JSON.stringify(v))
  } catch {
    /* 保存できなくても動作には影響しない */
  }
}

function sideLabel(side) {
  if (!lr.value) return '受信'
  return side === 'L' ? '左 (L)' : '右 (R)'
}

function rawFull(side) {
  const ch = channelById(sides[side].channel)
  if (!ch || talking.side === side) return false
  return ch.speakers.length >= ch.max_speakers
}

/** 割り込みの強さ（スーパーユーザー 2 / 管理者 1 / 一般 0） */
const rank = (u) => (u?.superuser ? 2 : u?.admin ? 1 : 0)

/** 上位のロールは下位の人の発言を止めて話せる */
function canPreempt(side) {
  const ch = channelById(sides[side].channel)
  const me = rank(session.user)
  return me > 0 && rawFull(side) && ch.speakers.some((s) => rank(s) < me)
}

/** 発言者の表示行数（発言枠ぶん確保して、話し始めても表示がずれないようにする。最大 3 行） */
function speakerRows(side) {
  const ch = channelById(sides[side].channel)
  return Math.min(Math.max(ch?.max_speakers ?? 1, 1), 3)
}

function slotsFull(side) {
  return rawFull(side) && !canPreempt(side)
}

function beep(freq, ms = 70) {
  if (!audioCtx) return
  const osc = audioCtx.createOscillator()
  const gain = audioCtx.createGain()
  osc.frequency.value = freq
  gain.gain.value = 0.08
  osc.connect(gain).connect(audioCtx.destination)
  osc.start()
  osc.stop(audioCtx.currentTime + ms / 1000)
}

function waitIceGathering(peer, timeoutMs = 3000) {
  if (peer.iceGatheringState === 'complete') return Promise.resolve()
  return new Promise((resolve) => {
    const done = () => {
      peer.removeEventListener('icegatheringstatechange', check)
      resolve()
    }
    const check = () => peer.iceGatheringState === 'complete' && done()
    peer.addEventListener('icegatheringstatechange', check)
    setTimeout(done, timeoutMs)
  })
}

/* ---------------- 音声出力（LR のときは Web Audio で左右に振る） ---------------- */

function ensureNodes(side) {
  const leg = legs[side]
  if (leg.gain || !audioCtx || !leg.stream) return
  try {
    leg.source = audioCtx.createMediaStreamSource(leg.stream)
    leg.gain = audioCtx.createGain()
    leg.panner = audioCtx.createStereoPanner ? audioCtx.createStereoPanner() : null
    leg.source.connect(leg.gain)
    if (leg.panner) leg.gain.connect(leg.panner).connect(audioCtx.destination)
    else leg.gain.connect(audioCtx.destination)
    if (!leg.panner) panningOk.value = false
  } catch {
    panningOk.value = false
    leg.gain = null
  }
}

/** LR なら Web Audio（左右に定位）、そうでなければ audio 要素で再生（エコーキャンセルが効きやすい） */
function applyOutput(side) {
  const leg = legs[side]
  const el = audioEls[side].value
  if (!el || !leg.stream) return
  ensureNodes(side)
  const useGraph = lr.value && !!leg.gain
  el.muted = useGraph
  el.volume = sides[side].volume
  if (leg.gain) leg.gain.gain.value = useGraph ? sides[side].volume : 0
  if (leg.panner) leg.panner.pan.value = side === 'L' ? -1 : 1
  el.play().catch(() => {})
}

/* ---------------- 音声を WebSocket で運ぶとき（v0.6.5） ---------------- */

const SIDE_BYTE = { L: 0, R: 1 }

function ensureWorklet() {
  if (!workletReady) {
    if (!audioCtx.audioWorklet) return Promise.reject(new Error('このブラウザは音声の処理（AudioWorklet）に対応していません'))
    workletReady = audioCtx.audioWorklet.addModule('/macross-audio.js').catch((e) => {
      workletReady = null
      throw e
    })
  }
  return workletReady
}

/** マイク → 16kHz・μ-law の 20ms フレーム。発言が許可されている間だけ WebSocket で送る */
async function ensureCapture() {
  await ensureWorklet()
  if (capture && capture.stream === micStream) return
  stopCapture()
  const source = audioCtx.createMediaStreamSource(micStream)
  const node = new AudioWorkletNode(audioCtx, 'macross-capture', { numberOfInputs: 1, numberOfOutputs: 1, outputChannelCount: [1] })
  // 出力をどこかにつながないと処理されないブラウザがあるので、音量 0 でつないでおく
  const sink = audioCtx.createGain()
  sink.gain.value = 0
  source.connect(node).connect(sink).connect(audioCtx.destination)
  node.port.onmessage = (e) => sendAudio(e.data)
  capture = { node, source, sink, stream: micStream }
  if (talking.state === 'on') node.port.postMessage({ on: true })
}

function stopCapture() {
  if (!capture) return
  capture.node.port.onmessage = null
  capture.source.disconnect()
  capture.node.disconnect()
  capture.sink.disconnect()
  capture = null
}

function setCapture(on) {
  capture?.node.port.postMessage({ on })
}

function sendAudio(frame) {
  const side = talking.side
  if (talking.state !== 'on' || !side || !ws || ws.readyState !== WebSocket.OPEN) return
  // 回線が詰まっているときは溜めずに捨てる（遅れて届くより途切れる方がよい）
  if (ws.bufferedAmount > 32 * 1024) return
  const b = new Uint8Array(frame.length + 1)
  b[0] = SIDE_BYTE[side]
  b.set(frame, 1)
  ws.send(b)
}

/** サーバから届いた音声（1 バイト目が受聴口）を、その受聴口の再生ノードへ */
function onAudio(buf) {
  if (buf.byteLength < 2) return
  const side = new Uint8Array(buf, 0, 1)[0] === 0 ? 'L' : 'R'
  const player = legs[side].player
  if (!player) return
  const body = buf.slice(1)
  player.port.postMessage(body, [body])
}

/* ---------------- 位置情報（GPS） ---------------- */

const GEO_MIN_MS = 5000 // 送信間隔の下限
const GEO_MOVE_M = 10 // これ以上動いたら間隔に関係なく送る（ただし 1 秒に 1 回まで）

function distanceM(a, b) {
  const R = 6371000
  const rad = Math.PI / 180
  const dLat = (b.lat - a.lat) * rad
  const dLon = (b.lon - a.lon) * rad
  const h = Math.sin(dLat / 2) ** 2 + Math.cos(a.lat * rad) * Math.cos(b.lat * rad) * Math.sin(dLon / 2) ** 2
  return 2 * R * Math.asin(Math.sqrt(h))
}

function startGeo() {
  if (!cfg.location) return
  if (!navigator.geolocation) {
    geo.value = 'unsupported'
    return
  }
  geo.value = 'waiting'
  geoWatch = navigator.geolocation.watchPosition(
    (pos) => {
      const c = pos.coords
      const now = Date.now()
      const cur = { lat: c.latitude, lon: c.longitude }
      geo.value = 'on'
      if (lastGeo) {
        const dt = now - lastGeo.t
        if (dt < 1000 || (dt < GEO_MIN_MS && distanceM(lastGeo, cur) < GEO_MOVE_M)) return
      }
      lastGeo = { ...cur, t: now }
      send({ type: 'location', lat: c.latitude, lon: c.longitude, alt: c.altitude, accuracy: c.accuracy })
    },
    (err) => {
      geo.value = err.code === err.PERMISSION_DENIED ? 'denied' : geo.value === 'on' ? 'on' : 'waiting'
    },
    { enableHighAccuracy: true, maximumAge: 5000, timeout: 30000 },
  )
}

function stopGeo() {
  if (geoWatch !== null) navigator.geolocation?.clearWatch(geoWatch)
  geoWatch = null
  lastGeo = null
  geo.value = 'off'
}

/* ---------------- 接続 ---------------- */

/** 「接続する」ボタン（マイク・音の再生の許可にはタップが必要なので、最初はここから） */
async function connect() {
  want = true
  retryCount = 0
  savePref('want', true)
  resumable.value = false
  message.value = ''
  await open()
}

/** 接続を開く（自動再接続でも使う。マイクと AudioContext は切断するまで使い回す） */
async function open() {
  clearTimeout(retryTimer)
  if (status.value !== 'reconnecting') status.value = 'connecting'
  try {
    if (!audioCtx) {
      // iOS Safari の自動再生制限のため、クリック直後に AudioContext を作る
      audioCtx = new (window.AudioContext || window.webkitAudioContext)()
      for (const s of SIDES) audioEls[s].value?.play().catch(() => {})
    }
    audioCtx.resume?.()?.catch?.(() => {})
    if (!micStream || micStream.getAudioTracks().every((t) => t.readyState === 'ended')) {
      micStream = await navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true },
        video: false,
      })
    }
    Object.assign(cfg, await api.get('/api/config'))
    // ログインが切れていないか（切れていれば 401 でログイン画面へ）
    await api.get('/api/me')
    voice.value = await api.get('/api/tts/voice').catch(() => null)
    if (!want) return // 待っている間に「切断する」が押された

    const proto = location.protocol === 'https:' ? 'wss' : 'ws'
    const sock = new WebSocket(`${proto}://${location.host}/ws`)
    sock.binaryType = 'arraybuffer'
    ws = sock
    sock.onmessage = (e) => {
      if (ws !== sock) return
      clearTimeout(pongTimer)
      if (typeof e.data !== 'string') onAudio(e.data)
      else onMessage(JSON.parse(e.data))
    }
    sock.onclose = () => {
      if (ws === sock) lost('サーバとの接続が切れました')
    }
    clearInterval(pingTimer)
    pingTimer = setInterval(() => {
      if (ws !== sock || sock.readyState !== WebSocket.OPEN) return
      send({ type: 'ping' })
      clearTimeout(pongTimer)
      pongTimer = setTimeout(() => ws === sock && lost('サーバからの応答がありません'), PONG_WAIT_MS)
    }, PING_MS)
    await requestWakeLock()
  } catch (e) {
    if (e.name === 'NotAllowedError') disconnect('マイクの使用が許可されていません')
    else if (e.status === 401) {
      disconnect('ログインの有効期限が切れました。もう一度ログインしてください')
      session.user = null
      router.push('/login')
    } else lost(e.message || '接続できません')
  }
}

async function requestWakeLock() {
  if (wakeLock || document.visibilityState !== 'visible') return
  try {
    wakeLock = (await navigator.wakeLock?.request('screen')) ?? null
    wakeLock?.addEventListener?.('release', () => (wakeLock = null))
  } catch {
    /* 画面スリープ防止は任意 */
  }
}

/** 接続が切れた。「切断する」を押していなければ、少し待って再接続する */
function lost(reason) {
  if (!want) {
    disconnect(reason)
    return
  }
  teardown()
  status.value = 'reconnecting'
  const delay = RETRY_DELAYS[Math.min(retryCount, RETRY_DELAYS.length - 1)]
  retryCount++
  message.value = `${reason}。${Math.round(delay / 1000)}秒後に再接続します…`
  clearTimeout(retryTimer)
  retryTimer = setTimeout(open, delay)
}

/** 画面に戻った・ネットにつながったときは待たずに再接続する */
function retryNow() {
  if (want && status.value === 'reconnecting') {
    clearTimeout(retryTimer)
    open()
  }
}

function onVisible() {
  if (document.visibilityState !== 'visible') return
  audioCtx?.resume?.()?.catch?.(() => {})
  if (status.value === 'connected') {
    requestWakeLock()
    // 画面を消している間に通信が止まっていないか確かめる
    const sock = ws
    send({ type: 'ping' })
    clearTimeout(pongTimer)
    pongTimer = setTimeout(() => ws === sock && lost('サーバからの応答がありません'), PONG_WAIT_MS)
  }
  retryNow()
}

/* ---------------- ロック画面の表示（Media Session） ---------------- */

const nowPlaying = computed(() =>
  activeSides.value
    .map((s) => channelById(sides[s].channel)?.name)
    .filter(Boolean)
    .join(' / '),
)

function updateMediaSession() {
  const ms = navigator.mediaSession
  if (!ms) return
  try {
    if (status.value === 'connected' || status.value === 'reconnecting') {
      ms.metadata = new MediaMetadata({
        title: status.value === 'connected' ? `受信中: ${nowPlaying.value || 'チャンネル未選択'}` : '再接続中…',
        artist: 'Macross 無線',
        artwork: [
          { src: '/icon-192.png', sizes: '192x192', type: 'image/png' },
          { src: '/icon-512.png', sizes: '512x512', type: 'image/png' },
        ],
      })
      ms.playbackState = 'playing'
    } else {
      ms.metadata = null
      ms.playbackState = 'none'
    }
  } catch {
    /* 対応していないブラウザ */
  }
}
watch([status, nowPlaying], updateMediaSession)

function setupMediaSession() {
  const ms = navigator.mediaSession
  if (!ms) return
  const set = (action, fn) => {
    try {
      ms.setActionHandler(action, fn)
    } catch {
      /* 未対応の操作 */
    }
  }
  // ヘッドホン（Bluetooth・有線）の再生ボタン・ロック画面の再生/一時停止は PTT（v0.7）。
  // ブラウザには一押ししか届かない（押し始め・離した瞬間は分からない）ので、一押しで送信開始、もう一押しで停止
  const toggle = () => {
    toggleMediaPtt()
    // 受信は止めない（ブラウザが audio 要素を止めていたら戻す）。次の一押しも同じ操作で届くよう再生中のままにする
    for (const s of SIDES) audioEls[s].value?.play().catch(() => {})
    ms.playbackState = 'playing'
  }
  set('pause', toggle)
  set('play', toggle)
  set('stop', () => disconnect())
}

/* ---------------- 受聴口 ---------------- */

/** 最初の state を受け取ったら、前回のチャンネル（無ければ先頭）に参加する */
function autoJoin() {
  for (const side of activeSides.value) {
    const other = sides[side === 'L' ? 'R' : 'L'].channel
    let id = sides[side].channel
    if (!channelById(id) || (side === 'R' && id === other)) {
      id = channels.value.find((c) => side === 'L' || c.id !== other)?.id ?? null
    }
    if (id !== null) joinSide(side, id)
  }
}

async function joinSide(side, channelId) {
  closeLeg(side)
  sides[side].channel = channelId
  savePref('ch' + side, channelId)
  if (channelId === null || status.value !== 'connected') return
  sides[side].state = 'joining'
  if (wsAudio()) {
    await joinSideWs(side, channelId)
    return
  }
  try {
    const track = micStream.getAudioTracks()[0].clone()
    track.enabled = false
    const pc = new RTCPeerConnection({ iceServers: cfg.ice_servers })
    const stream = new MediaStream()
    legs[side] = { pc, track, stream }
    pc.addTrack(track, micStream)
    pc.ontrack = (e) => {
      stream.addTrack(e.track)
      audioEls[side].value.srcObject = stream
      applyOutput(side)
    }
    pc.onconnectionstatechange = () => {
      if (legs[side].pc === pc && ['failed', 'closed'].includes(pc.connectionState)) {
        closeLeg(side)
        message.value = `${sideLabel(side)} の音声接続が切れました。つなぎ直します…`
        // 音声だけ切れた（電波の切り替えなど）ときは、同じチャンネルに入り直す
        setTimeout(() => {
          if (status.value === 'connected' && sides[side].state === 'off' && sides[side].channel !== null) joinSide(side, sides[side].channel)
        }, 2000)
      }
    }
    await pc.setLocalDescription(await pc.createOffer())
    await waitIceGathering(pc)
    if (legs[side].pc !== pc) return // 待っている間に切り替えられた
    send({ type: 'join', side, channel: channelId, sdp: pc.localDescription.sdp })
  } catch (e) {
    closeLeg(side)
    message.value = e.message
  }
}

/** WebSocket で音声を運ぶときの参加。受信した音は再生ノード → MediaStream → audio 要素（WebRTC のときと同じ出口） */
async function joinSideWs(side, channelId) {
  const token = {}
  legs[side] = { token }
  try {
    await ensureCapture()
    if (legs[side].token !== token) return // 待っている間に切り替えられた
    const player = new AudioWorkletNode(audioCtx, 'macross-player', { numberOfInputs: 0, numberOfOutputs: 1, outputChannelCount: [1] })
    const dest = audioCtx.createMediaStreamDestination()
    player.connect(dest)
    legs[side] = { token, player, dest, stream: dest.stream }
    audioEls[side].value.srcObject = dest.stream
    applyOutput(side)
    send({ type: 'join', side, channel: channelId })
  } catch (e) {
    if (legs[side].token === token) closeLeg(side)
    message.value = e.message
  }
}

/** 受聴口をブラウザ側で閉じる（サーバへの leave は送らない） */
function closeLeg(side) {
  const leg = legs[side]
  if (talking.side === side) pttUp()
  leg.pc?.close()
  leg.player?.disconnect()
  leg.dest?.disconnect()
  leg.track?.stop()
  leg.source?.disconnect()
  leg.gain?.disconnect()
  leg.panner?.disconnect()
  legs[side] = {}
  sides[side].state = 'off'
  const el = audioEls[side].value
  if (el) el.srcObject = null
}

function leaveSide(side) {
  if (sides[side].state !== 'off') send({ type: 'leave', side })
  closeLeg(side)
}

function onSelect(side, value) {
  const id = value === '' ? null : Number(value)
  if (sides[side].state !== 'off') send({ type: 'leave', side })
  joinSide(side, id)
}

function toggleLr() {
  lr.value = !lr.value
  savePref('lr', lr.value)
  if (lr.value) {
    const other = sides.L.channel
    let id = sides.R.channel
    if (!channelById(id) || id === other) id = channels.value.find((c) => c.id !== other)?.id ?? null
    if (status.value === 'connected' && id !== null) joinSide('R', id)
  } else {
    leaveSide('R')
    ttsSide.value = 'L'
  }
  applyOutput('L')
}

function setVolume(side, v) {
  sides[side].volume = Number(v)
  applyOutput(side)
}

/* ---------------- サーバからのメッセージ ---------------- */

async function onMessage(msg) {
  switch (msg.type) {
    case 'state': {
      const first = status.value === 'connecting' || status.value === 'reconnecting'
      online.value = msg.online
      maxConnections.value = msg.max_connections
      channels.value = msg.channels
      if (first) {
        status.value = 'connected'
        retryCount = 0
        if (message.value.includes('再接続')) message.value = ''
        autoJoin()
        startGeo()
      } else {
        // 使えるチャンネルが変わった（管理者が権限を変更した・チャンネルが削除された）
        for (const side of SIDES) {
          if (sides[side].state === 'off' && sides[side].channel !== null && !channelById(sides[side].channel)) {
            sides[side].channel = null
          }
        }
      }
      break
    }
    case 'answer': {
      const leg = legs[msg.side]
      if (!leg.pc || sides[msg.side].state !== 'joining') break
      await leg.pc.setRemoteDescription({ type: 'answer', sdp: msg.sdp })
      sides[msg.side].state = 'on'
      break
    }
    case 'joined':
      // 音声を WebSocket で運ぶとき、サーバが Janus に参加し終えた
      if (legs[msg.side].player && sides[msg.side].state === 'joining') sides[msg.side].state = 'on'
      break
    case 'left':
      closeLeg(msg.side)
      message.value = `${sideLabel(msg.side)}: ${msg.reason}`
      break
    case 'ptt':
      if (msg.granted) {
        if (pressed === msg.side && talking.side === msg.side) {
          legs[msg.side].track && (legs[msg.side].track.enabled = true)
          setCapture(true)
          talking.state = 'on'
          beep(880)
        } else {
          send({ type: 'ptt', side: msg.side, on: false })
        }
      } else if (talking.side === msg.side) {
        if (msg.reason) {
          message.value = msg.reason
          beep(220, 150)
        }
        // ヘッドホンの一押しで要求していたら、次の一押しで改めて要求できるようにする（止める操作として使わない）
        if (latched) {
          clearLatch()
          pressed = null
        }
        stopTalkingLocal()
      }
      break
    case 'tts': {
      const ch = channelById(msg.channel)
      ttsLog.value.unshift({ ...msg, key: Math.random(), channelName: ch?.name ?? '' })
      ttsLog.value.splice(30)
      break
    }
    case 'error':
      message.value = msg.message
      if (status.value === 'connecting' || status.value === 'reconnecting') disconnect(msg.message)
      break
    case 'hangup':
      if (msg.retry) lost(msg.reason)
      else disconnect(msg.reason)
      break
    case 'pong':
      break
    case 'role':
      // 管理者が権限を変えた。メニューをすぐ切り替え、管理系の画面を開いていたら無線画面へ戻す
      if (session.user) {
        session.user.admin = msg.admin
        session.user.superuser = msg.superuser
        if (!msg.admin && router.currentRoute.value.meta.admin) router.push('/radio')
      }
      message.value = msg.admin ? '管理者の権限が付与されました' : '管理者の権限が解除されました'
      break
    case 'renumbered':
      // 管理者が ID を詰め直した（パスワードはそのまま。次からは新しい ID でログインする）
      if (session.user) session.user.display_id = msg.display_id
      message.value = `あなたのログイン ID が ${msg.display_id} に変わりました（パスワードはそのままです）`
      break
  }
}

function send(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj))
}

/* ---------------- PTT ---------------- */

function pttDown(side, e) {
  if (sides[side].state !== 'on' || pressed) return
  e?.preventDefault?.()
  if (e?.pointerId !== undefined) e.currentTarget.setPointerCapture(e.pointerId)
  pressed = side
  message.value = ''
  talking.side = side
  talking.state = 'requesting'
  send({ type: 'ptt', side, on: true })
}

function stopTalkingLocal() {
  for (const s of SIDES) if (legs[s].track) legs[s].track.enabled = false
  setCapture(false)
  talking.side = null
  talking.state = 'off'
}

/* ---- ヘッドホン・メディアキーで PTT（v0.7） ---- */

/** ヘッドホンの一押しで送信を始めた（もう一押しで止める）。押している間だけの操作では false */
let latched = false
let latchTimer = null
/** メディアキーの押下・解放を keydown / keyup で受け取った時刻（同じ操作の Media Session を二重に扱わない） */
let mediaKeyAt = 0
const MEDIA_PTT_MAX_MS = 30000 // 一押しで始めた送信の止め忘れを防ぐ
const MEDIA_KEYS = ['MediaPlayPause', 'MediaPlay', 'MediaPause']

function clearLatch() {
  latched = false
  clearTimeout(latchTimer)
  latchTimer = null
}

/** ヘッドホンの再生ボタン（Media Session の play / pause）: 一押しで送信開始、もう一押しで停止。送るのは L（Space と同じ） */
function toggleMediaPtt() {
  if (Date.now() - mediaKeyAt < 500) return // keydown / keyup で処理済み（押している間だけ送信）
  if (status.value !== 'connected') return
  if (pressed) {
    pttUp()
    return
  }
  if (sides.L.state !== 'on') return
  pttDown('L')
  if (pressed !== 'L') return
  latched = true
  clearTimeout(latchTimer)
  latchTimer = setTimeout(() => {
    if (!latched) return
    pttUp()
    message.value = `ヘッドホンでの送信を ${MEDIA_PTT_MAX_MS / 1000} 秒で止めました`
  }, MEDIA_PTT_MAX_MS)
}

function pttUp() {
  clearLatch()
  if (!pressed) return
  const side = pressed
  pressed = null
  if (talking.state === 'on') beep(440)
  if (talking.state !== 'off') send({ type: 'ptt', side, on: false })
  stopTalkingLocal()
}

/** 無線画面を表示している（他の画面へ移っても接続は保つが、キー操作は受け付けない） */
let shown = true

function onKey(e) {
  if (!shown) return
  // PC のメディアキー・一部の有線ヘッドセット: 押下と解放が届くので、画面の PTT と同じく押している間だけ送信
  if (MEDIA_KEYS.includes(e.key)) {
    e.preventDefault()
    mediaKeyAt = Date.now()
    if (e.type === 'keyup') {
      if (pressed === 'L' && !latched) pttUp()
    } else if (!e.repeat && !pressed) {
      pttDown('L')
    }
    return
  }
  const side = e.code === 'Space' ? 'L' : e.code === 'Enter' && lr.value ? 'R' : null
  if (!side) return
  if (e.type === 'keyup' && pressed === side) {
    e.preventDefault()
    pttUp()
    return
  }
  if (['INPUT', 'TEXTAREA', 'SELECT'].includes(e.target.tagName) || e.target.closest('button:not(.ptt), a, summary, [contenteditable="true"]')) return
  e.preventDefault()
  if (e.type === 'keydown' && !e.repeat) pttDown(side)
}

/* ---------------- 読み上げ ---------------- */

function sendTts() {
  const text = ttsText.value.trim()
  if (!text) return
  if (sides[ttsSide.value].state !== 'on') {
    message.value = '読み上げ先のチャンネルに参加していません'
    return
  }
  message.value = ''
  send({ type: 'tts', side: ttsSide.value, text })
  ttsText.value = ''
}

/** 通信だけを片付ける（マイク・AudioContext は残す。再接続で使い回す） */
function teardown() {
  stopGeo()
  clearLatch()
  pressed = null
  stopTalkingLocal()
  for (const s of SIDES) closeLeg(s)
  channels.value = []
  clearInterval(pingTimer)
  clearTimeout(pongTimer)
  if (ws) {
    const sock = ws
    ws = null
    sock.onclose = null
    sock.close()
  }
}

/** 切断（「切断する」・やり直しても直らないエラー）。自動再接続もしない */
function disconnect(reason = '') {
  want = false
  savePref('want', false)
  clearTimeout(retryTimer)
  teardown()
  status.value = 'idle'
  if (reason) message.value = reason
  stopCapture()
  micStream?.getTracks().forEach((t) => t.stop())
  micStream = null
  audioCtx?.close()
  audioCtx = null
  workletReady = null
  wakeLock?.release?.()
  wakeLock = null
}

onMounted(() => {
  window.addEventListener('keydown', onKey)
  window.addEventListener('keyup', onKey)
  document.addEventListener('visibilitychange', onVisible)
  window.addEventListener('online', retryNow)
  compactQuery.addEventListener?.('change', onCompact)
  setupMediaSession()
})
// 地図・管理などへ移っても無線はつないだまま（App.vue の keep-alive）。キー操作だけ止める
onActivated(() => (shown = true))
onDeactivated(() => {
  shown = false
  pttUp()
})
// ログアウトしたときなど
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKey)
  window.removeEventListener('keyup', onKey)
  document.removeEventListener('visibilitychange', onVisible)
  window.removeEventListener('online', retryNow)
  compactQuery.removeEventListener?.('change', onCompact)
  disconnect()
  updateMediaSession()
})
</script>

<template>
  <div class="container radio-page">
    <section class="radio-toolbar panel" aria-label="無線の接続と受聴モード">
      <div class="row connection-controls">
        <span class="connection-status" :class="status"><i aria-hidden="true"></i>{{ { idle: '未接続', connecting: '接続中…', connected: '接続済み', reconnecting: '再接続中…' }[status] }}</span>
        <span v-if="status === 'connected'" class="connection-count">{{ online }} / {{ maxConnections }} 人</span>
        <button v-if="status === 'idle' || status === 'connecting'" :disabled="status === 'connecting'" @click="connect">{{ status === 'connecting' ? '接続中…' : '接続する' }}</button>
        <button v-else class="secondary" @click="disconnect()">切断する</button>
      </div>
      <div class="row mode-controls">
        <div class="segmented" role="group" aria-label="受聴モード">
          <button type="button" :class="{ selected: !lr }" :aria-pressed="!lr" @click="lr && toggleLr()">通常</button>
          <button type="button" :class="{ selected: lr }" :aria-pressed="lr" @click="!lr && toggleLr()">LR受聴</button>
        </div>
        <span class="muted mode-hint"><UiIcon name="headphones" /> {{ lr ? '左右の耳で別のチャンネルを受聴' : 'チャンネルを選んで、押して話す' }}</span>
        <span v-if="status === 'connected' && cfg.location" class="geo" :class="{ shared: geo === 'on' }"><UiIcon name="map" />位置情報：{{ { off: '—', waiting: '取得中…', on: '管理者に共有中', denied: '許可されていません', unsupported: 'このブラウザは未対応' }[geo] }}</span>
      </div>
    </section>
    <p v-if="lr && !panningOk" class="error" role="alert">このブラウザは左右の振り分けに対応していないため、両方とも中央で聞こえます。</p>
    <button v-if="status === 'idle' && resumable" type="button" class="resume" @click="connect"><UiIcon name="refresh" /><span><strong>タップして再接続</strong><small>前回は無線に接続していました</small></span></button>
    <p v-if="message" class="error" role="alert">{{ message }}</p>
    <div class="radio-layout" :class="{ 'with-tts': status === 'connected' }">
      <section class="radio-main" aria-label="受信・送信チャンネル">
        <div class="sides" :class="{ two: lr }">
          <div v-for="side in activeSides" :key="side" class="panel side">
            <div class="side-heading"><span v-if="lr" class="side-letter">{{ side }}</span><h2>{{ lr ? side === 'L' ? '左チャンネル' : '右チャンネル' : '受信チャンネル' }}</h2><span class="status-chip" :class="{ success: sides[side].state === 'on', warning: sides[side].state === 'joining' }">{{ { off: '未参加', joining: '参加中…', on: '参加中' }[sides[side].state] }}</span></div>
            <div class="channel-select">
              <ChannelBadge :id="sides[side].channel" />
              <select :aria-label="lr ? `${sideLabel(side)}のチャンネル` : '受信チャンネル'" :value="sides[side].channel ?? ''" :disabled="status !== 'connected'" @change="onSelect(side, $event.target.value)">
                <option value="">チャンネル未選択</option>
                <option v-for="c in channels" :key="c.id" :value="c.id" :disabled="lr && c.id === sides[side === 'L' ? 'R' : 'L'].channel">{{ c.name }}</option>
              </select>
              <div class="channel-counts"><span>{{ channelById(sides[side].channel)?.listeners ?? '—' }}人が参加</span><span>発言枠 {{ channelById(sides[side].channel)?.speakers.length ?? '—' }} / {{ channelById(sides[side].channel)?.max_speakers ?? '—' }}</span></div>
            </div>
            <ul class="speakers" :class="{ receiving: channelById(sides[side].channel)?.speakers.length }" :style="{ minHeight: speakerRows(side) * 32 + 20 + 'px' }" aria-live="polite">
              <template v-if="channelById(sides[side].channel)?.speakers.length"><li v-for="s in channelById(sides[side].channel).speakers" :key="s.id" :class="{ self: s.id === session.user?.id }"><UiIcon :name="s.id === session.user?.id ? 'mic' : 'volume'" /><span>{{ s.id === session.user?.id ? '送信中' : '受信中' }}</span><strong>{{ s.name }}</strong><span>({{ s.id }})</span><span v-if="s.superuser" class="tag su">SU</span><span v-else-if="s.admin" class="tag">管理者</span><span v-if="s.id === session.user?.id">あなた</span></li></template>
              <li v-else class="muted idle-line">{{ channelById(sides[side].channel) ? '現在発言なし' : 'チャンネル未選択' }}</li>
            </ul>
            <button class="ptt" :class="{ on: talking.side === side && talking.state === 'on', requesting: talking.side === side && talking.state === 'requesting', full: slotsFull(side), preempt: canPreempt(side) }" :disabled="sides[side].state !== 'on' || (talking.side && talking.side !== side)" :aria-pressed="talking.side === side && talking.state === 'on'" @pointerdown="pttDown(side, $event)" @pointerup="pttUp" @pointercancel="pttUp" @lostpointercapture="pttUp" @contextmenu.prevent>
              <UiIcon name="mic" /><span class="ptt-copy"><strong v-if="talking.side === side && talking.state === 'on'">送信中</strong><strong v-else-if="talking.side === side">接続待ち…</strong><strong v-else-if="canPreempt(side)">割り込んで話す</strong><strong v-else-if="slotsFull(side)">発言枠いっぱい</strong><strong v-else>押して話す</strong><small>押している間だけ送信</small></span><kbd>{{ side === 'L' ? 'Space' : 'Enter' }}</kbd>
            </button>
            <label class="volume"><span>音量</span><UiIcon name="volume" /><input type="range" min="0" max="1" step="0.05" :aria-label="`${sideLabel(side)}の音量`" :value="sides[side].volume" @input="setVolume(side, $event.target.value)" /><output>{{ Math.round(sides[side].volume * 100) }}%</output></label>
          </div>
        </div>
        <p class="transmit-note panel"><UiIcon name="mic" />ボタンを押している間だけ送信・録音されます。画面を消しても受信を続けるには、このページを開いたままにしてください。<br />ヘッドホンの再生ボタンでも送信できます（{{ lr ? '左 (L) のチャンネル。' : '' }}一押しで送信開始、もう一押しで停止。{{ MEDIA_PTT_MAX_MS / 1000 }} 秒で自動停止。PC のメディアキーは押している間だけ送信）。スマホでは長押しが音声アシスタントに使われるので、一押しで操作してください。</p>
      </section>
      <aside v-if="status === 'connected'" class="panel tts-panel">
        <details class="tts-details" :open="!compact">
        <summary><h2><UiIcon name="volume" /> 読み上げ</h2><span class="muted">テキストを音声で送信</span></summary>
        <p v-if="!cfg.tts" class="muted">サーバで読み上げが無効になっています。</p>
        <template v-else>
          <form @submit.prevent="sendTts">
            <label for="tts-destination">送信先</label><select v-if="lr" id="tts-destination" v-model="ttsSide"><option v-for="s in SIDES" :key="s" :value="s">{{ s }}｜{{ channelById(sides[s].channel)?.name ?? '未選択' }}</option></select><div v-else class="tts-destination"><ChannelBadge :id="sides.L.channel" />{{ channelById(sides.L.channel)?.name ?? 'チャンネル未選択' }}</div>
            <label for="tts-message" class="muted">読み上げる文章</label><textarea id="tts-message" v-model="ttsText" rows="4" :maxlength="cfg.tts_max_chars" placeholder="読み上げる文章を入力" /><div class="char-count muted">{{ ttsText.length }} / {{ cfg.tts_max_chars }}</div>
            <button type="submit" class="outline tts-send" :disabled="!ttsText.trim()"><UiIcon name="volume" />読み上げで送信</button>
          </form>
          <details v-if="voice" class="voice-info"><summary><UiIcon name="info" /> 音声情報</summary><p class="muted">{{ voice.model }} / 高さ {{ voice.pitch > 0 ? '+' : '' }}{{ voice.pitch }} / 速さ ×{{ voice.speed }} / 声質 {{ voice.alpha }}</p></details>
          <h3 class="log-title">読み上げ履歴</h3><ul class="log"><li v-for="t in ttsLog" :key="t.key"><span class="muted">{{ t.time }} <span class="log-channel">{{ t.channelName }}</span> {{ t.name }}</span><p>{{ t.text }}</p></li><li v-if="!ttsLog.length" class="muted">まだ読み上げはありません。</li></ul>
        </template>
        </details>
      </aside>
    </div>
    <audio ref="audioElL" autoplay playsinline></audio><audio ref="audioElR" autoplay playsinline></audio>
  </div>
</template>

<style scoped>
.radio-toolbar { padding: 16px 20px; margin-bottom: 20px; display: flex; gap: 16px; flex-wrap: wrap; align-items: center; }
.connection-controls { margin-left: auto; order: 2; }
.mode-controls { flex: 1; }
.connection-status { display: inline-flex; align-items: center; gap: 9px; font-weight: 700; white-space: nowrap; color: var(--muted); }
.connection-status i { width: 12px; height: 12px; border-radius: 50%; background: currentColor; }
.connection-status.connected, .geo.shared { color: var(--ok); }
.connection-status.connecting, .connection-status.reconnecting { color: var(--warn); }
.connection-status.reconnecting i { animation: blink 1s infinite; }
@keyframes blink { 50% { opacity: .2; } }
.resume { width: 100%; display: flex; align-items: center; justify-content: center; gap: 14px; min-height: 84px; margin: 0 0 16px; border-radius: 12px; font-size: 1.1rem; }
.resume .ui-icon { width: 32px; height: 32px; }
.resume span { display: grid; text-align: left; gap: 2px; }
.resume small { font-weight: 400; font-size: .8rem; }
.tts-details > summary { display: flex; align-items: baseline; gap: 12px; flex-wrap: wrap; cursor: pointer; list-style: none; margin-bottom: 16px; }
.tts-details > summary::-webkit-details-marker { display: none; }
.tts-details > summary h2 { margin: 0; }
.tts-details:not([open]) > summary { margin-bottom: 0; }
.tts-details > summary::after { content: '⌄'; margin-left: auto; color: var(--muted); }
.tts-details[open] > summary::after { content: '⌃'; }
.connection-count { white-space: nowrap; }
.geo { font-size: .85rem; }
.radio-layout { display: grid; gap: 20px; }
.radio-layout.with-tts { grid-template-columns: minmax(0, 1fr) 330px; align-items: start; }
.radio-main { min-width: 0; }
.sides { display: grid; gap: 18px; }
.sides.two { grid-template-columns: repeat(2, minmax(0, 1fr)); }
.side { display: flex; flex-direction: column; gap: 22px; }
.side-heading { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
.side-heading h2 { margin: 0; font-size: 1.3rem; flex: 1; }
.side-heading .status-chip { font-size: .75rem; }
.side-letter { display: grid; place-items: center; width: 40px; height: 40px; border-radius: 8px; background: var(--accent); color: #fff; font-weight: 750; font-size: 1.5rem; }
.channel-select { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
.channel-select select { flex: 1; width: 100px; font-size: 1.25rem; font-weight: 700; min-height: 62px; }
.channel-counts { width: 100%; display: flex; justify-content: space-between; font-size: .85rem; color: var(--muted); }
.speakers, .log { list-style: none; padding: 0; margin: 0; }
.speakers { display: flex; flex-direction: column; justify-content: center; padding: 10px 14px; background: var(--soft); border: 1px solid var(--line); border-radius: 9px; }
.speakers.receiving { background: var(--ok-bg); color: var(--ok); }
.speakers li.self { color: var(--talk); }
.speakers li { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; font-size: .9rem; }
.idle-line { justify-content: center; }
.ptt { width: 100%; min-height: 158px; display: flex; align-items: center; justify-content: center; gap: 18px; padding: 20px; border-radius: 12px; background: var(--accent); border: 3px solid transparent; color: white; user-select: none; -webkit-user-select: none; -webkit-touch-callout: none; touch-action: none; transition: background .1s, transform .1s; }
.ptt > .ui-icon { width: 42px; height: 54px; }
.ptt-copy { display: grid; gap: 4px; text-align: left; }
.ptt-copy strong { font-size: clamp(1.3rem, 2vw, 2rem); }
.ptt-copy small { font-size: .8rem; font-weight: 400; }
.ptt kbd { padding: 4px 8px; border: 1px solid #ffffffb0; border-radius: 6px; font: 600 .85rem/1.4 inherit; }
.ptt:not(:disabled):active, .ptt.requesting { transform: scale(.985); }
.ptt.on, .ptt.on:hover { background: #c52a31; border-color: #ffb5b8; }
.ptt.full { background: #70501b; }
.ptt.preempt { border-color: #e6b354; }
.volume { display: flex; align-items: center; gap: 10px; margin: auto 0 0; }
.volume input { flex: 1; min-width: 50px; }
.volume output { min-width: 42px; text-align: right; }
.transmit-note { display: flex; align-items: center; gap: 12px; padding: 14px 20px; margin: 18px 0 0; font-size: .9rem; }
.tts-panel h2 { margin-bottom: 2px; }
.tts-panel > .muted { margin-bottom: 20px; }
.tts-send { width: 100%; }
.tts-destination { display: flex; align-items: center; gap: 10px; padding: 8px; border: 1px solid var(--line); border-radius: 8px; }
.tts-destination .channel-badge { width: 40px; height: 40px; }
.char-count { text-align: right; margin: 3px 0 12px; }
.voice-info { margin: 20px 0; padding: 10px; border: 1px solid var(--line); border-radius: 7px; }
.voice-info summary { cursor: pointer; font-size: .9rem; }
.voice-info p { margin: 12px 0 0; }
.log-title { margin: 20px 0 10px; padding-top: 18px; border-top: 1px solid var(--line); }
.log { max-height: 280px; overflow-y: auto; }
.log li { border-bottom: 1px solid var(--line); padding: 10px 0; overflow-wrap: anywhere; }
.log p { font-size: .9rem; margin: 8px 0 0; }
.log-channel { padding: 2px 7px; border: 1px solid var(--line); border-radius: 4px; }
.tag { font-size: .7rem; padding: 1px 6px; border-radius: 4px; color: var(--warn); background: var(--warn-bg); }
.tag.su { background: #eee4ff; color: #603b91; }
@media (max-width: 1150px) { .radio-layout.with-tts { grid-template-columns: 1fr; } .tts-panel { max-width: none; } }
@media (max-width: 760px) {
  /* スマホでは PTT ボタンが最初の画面に収まるよう、上の部分を詰める */
  .radio-toolbar { padding: 10px 12px; gap: 8px; margin-bottom: 12px; }
  .connection-controls { margin-left: 0; gap: 10px; }
  .connection-controls button { min-height: 38px; padding: 6px 14px; }
  .mode-controls { flex-basis: 100%; gap: 10px; }
  .mode-hint { display: none; }
  .side { gap: 12px; }
  .side-heading h2 { font-size: 1.1rem; }
  .side-letter { width: 32px; height: 32px; font-size: 1.2rem; }
  .channel-select { gap: 10px; }
  .channel-select select { min-height: 50px; font-size: 1.1rem; }
  .channel-select .channel-badge { width: 50px; height: 50px; }
  .channel-counts { margin-top: -4px; }
  /* PTT は親指で押しやすいよう大きく。LR のときは左右に並べる */
  .ptt { min-height: max(150px, 30vh); flex-direction: column; gap: 8px; text-align: center; }
  .ptt-copy { text-align: center; }
  .sides.two { grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 10px; }
  .sides.two .side { padding: 12px 10px; }
  .sides.two .side-heading h2 { display: none; }
  .sides.two .side-heading { justify-content: space-between; }
  .sides.two .channel-select .channel-badge, .sides.two .channel-counts span + span { display: none; }
  .sides.two .channel-select select { font-size: 1rem; min-height: 46px; }
  .sides.two .speakers li { font-size: .8rem; }
  .sides.two .ptt { min-height: max(140px, 26vh); padding: 14px 8px; }
  .sides.two .ptt-copy strong { font-size: 1.1rem; }
  .sides.two .ptt-copy small { display: none; }
  .sides.two .volume span, .sides.two .volume output { display: none; }
  .volume > span { display: none; }
  .transmit-note { margin-top: 12px; padding: 10px 14px; font-size: .8rem; }
  .resume { min-height: 72px; margin-bottom: 12px; }
}
/* タッチ端末ではキーボードの案内を出さない */
@media (max-width: 760px), (hover: none) and (pointer: coarse) { .ptt kbd { display: none; } }
</style>
