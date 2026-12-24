import { reactive, onBeforeUnmount } from 'vue'
import qrcode from 'qrcode-generator'

/** 把 qr_data 编码成二维码图片 data URL；已是图片则原样返回 */
function renderQr(data) {
  if (!data) return ''
  const s = String(data).trim()
  if (s.startsWith('data:image/')) return s
  if (s.startsWith('iVBOR')) return 'data:image/png;base64,' + s
  if (s.startsWith('/9j/')) return 'data:image/jpeg;base64,' + s
  try {
    const qr = qrcode(0, 'M')
    qr.addData(s)
    qr.make()
    return 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(qr.createSvgTag({ scalable: true }))
  } catch (e) {
    return ''
  }
}

/**
 * 通用扫码登录状态机：负责二维码渲染、倒计时、轮询与状态展示。
 * 各网盘协议差异（请求路径、参数、成功回填字段）由调用方通过 options 注入。
 *
 * @param {object} opts
 * @param {string} opts.beginUrl  获取二维码的 POST 地址
 * @param {string} opts.pollUrl   轮询状态的 POST 地址
 * @param {() => object} opts.beginBody  获取二维码请求体
 * @param {(token: string) => object} opts.pollBody  轮询请求体
 * @param {(data: object) => void} opts.onSuccess  成功回调（回填表单字段）
 * @param {number} opts.seconds  二维码有效期（秒）
 * @param {number} opts.interval 轮询间隔（毫秒）
 * @param {string} opts.pendingText 等待状态的文案
 */
export function useQrLogin(opts) {
  const scan = reactive({
    active: false,
    loading: false,
    polling: false,
    qrImg: '',
    token: '',
    extra: {},
    status: '',
    error: '',
    seconds: 0,
  })
  let pollTimer = null
  let countdownTimer = null

  function stop() {
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null }
    if (countdownTimer) { clearInterval(countdownTimer); countdownTimer = null }
  }

  function reset() {
    stop()
    Object.assign(scan, {
      active: false, loading: false, polling: false, qrImg: '', token: '', extra: {},
      status: '', error: '', seconds: 0,
    })
  }

  onBeforeUnmount(reset)

  async function pollOnce() {
    if (scan.polling || !scan.token || scan.seconds <= 0) return
    scan.polling = true
    try {
      const r = await fetch(opts.pollUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(opts.pollBody(scan.token, scan.extra)),
      })
      const data = await r.json().catch(() => ({}))
      if (!r.ok) throw new Error(typeof data === 'string' ? data : (data.message || '轮询失败'))
      if (data.status === 'ok') {
        stop()
        opts.onSuccess(data)
        scan.status = '成功'
        scan.seconds = 0
      } else if (data.status === 'pending') {
        scan.status = opts.pendingText || '等待扫码'
      }
    } catch (e) {
      scan.error = typeof e === 'string' ? e : (e.message || String(e))
    } finally {
      scan.polling = false
    }
  }

  async function start() {
    scan.error = ''
    scan.status = ''
    scan.loading = true
    scan.active = true
    stop()
    try {
      const r = await fetch(opts.beginUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(opts.beginBody()),
      })
      const data = await r.json().catch(() => ({}))
      if (!r.ok) throw new Error(typeof data === 'string' ? data : (data.message || '获取二维码失败'))
      if (!data.qr_data) throw new Error('二维码数据为空')
      scan.qrImg = renderQr(data.qr_data)
      scan.token = data.query_token || data.qr_token || ''
      scan.extra = data
      if (!scan.qrImg) throw new Error('二维码生成失败')
      scan.status = '等待扫码'
      scan.seconds = opts.seconds || 120
      countdownTimer = setInterval(() => {
        scan.seconds = Math.max(0, scan.seconds - 1)
        if (scan.seconds === 0) {
          stop()
          scan.status = '已过期'
          scan.error = '二维码已过期，请刷新后重试'
        }
      }, 1000)
      pollOnce()
      pollTimer = setInterval(pollOnce, opts.interval || 1500)
    } catch (e) {
      scan.error = typeof e === 'string' ? e : (e.message || String(e))
      scan.status = '失败'
    } finally {
      scan.loading = false
    }
  }

  return { scan, start, stop, reset }
}
