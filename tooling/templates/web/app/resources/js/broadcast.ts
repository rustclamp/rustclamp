// Live server events over WebSocket channels (rustclamp::broadcast, the
// `broadcast` feature). Not imported anywhere yet; to use it:
//
//   import { connect } from './broadcast'
//   const live = connect()
//   live.subscribe('orders', (event, data) => console.log(event, data))
//   live.subscribe('presence-room.1', (event, data) => {
//     // 'subscribed' brings the members, then 'member_added' / 'member_removed'
//   })
//
// Private and presence channels first ask /broadcasting/auth, with the session
// cookie, for a token. The socket reconnects and resubscribes when it drops.

type Listener = (event: string, data: unknown) => void

const defaultUrl = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.hostname}:6001`

export function connect(url = defaultUrl, authUrl = '/broadcasting/auth') {
  const listeners = new Map<string, Listener>()
  let socket: WebSocket

  const subscribe = async (channel: string) => {
    let line = `subscribe ${channel}`
    if (/^(private|presence)-/.test(channel)) {
      const response = await fetch(`${authUrl}?channel=${encodeURIComponent(channel)}`)
      if (!response.ok) return listeners.get(channel)?.('subscription_error', response.status)
      const { auth, member } = await response.json()
      line += ` ${auth} ${member}`
    }
    if (socket.readyState === WebSocket.OPEN) socket.send(line)
  }

  const open = () => {
    socket = new WebSocket(url)
    socket.onopen = () => listeners.forEach((_, channel) => subscribe(channel))
    socket.onmessage = (message) => {
      const { channel, event, data } = JSON.parse(message.data)
      listeners.get(channel)?.(event, data)
    }
    socket.onclose = () => setTimeout(open, 1000)
  }
  open()

  return {
    subscribe(channel: string, listener: Listener) {
      listeners.set(channel, listener)
      if (socket.readyState === WebSocket.OPEN) subscribe(channel)
    },
    unsubscribe(channel: string) {
      listeners.delete(channel)
      if (socket.readyState === WebSocket.OPEN) socket.send(`unsubscribe ${channel}`)
    },
  }
}
