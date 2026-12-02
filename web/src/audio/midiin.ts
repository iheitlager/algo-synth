// Web MIDI input (#10, #257): every message from every input goes to the
// engine as it came, and the engine reads it (ADR-0001); nothing here knows
// what a message means. Chrome and Firefox; Safari has no Web MIDI.
import { reactive } from 'vue'

export const midi = reactive({
  /** The browser has Web MIDI. */
  supported: typeof navigator !== 'undefined' && 'requestMIDIAccess' in navigator,
  /** The inputs connected now, by name. */
  inputs: [] as string[],
  /** A message came in the last moment, for the light. */
  active: false,
  /** Who masters the transport and tempo (#795): 'auto' (Live's port), 'off', or an input's name. */
  clock: 'auto' as string,
  /** Why there is no MIDI, if access was refused. */
  error: '',
})

export type MidiInMsg =
  | { t: 'midiIn'; i: number; b: [number, number, number] }
  // The connected inputs' names, joined: the engine knows a Push by it (#792).
  | { t: 'midiNames'; names: string }
  // Who masters the transport and tempo (#795): -2 auto, -1 off, else an input's place in the names.
  | { t: 'midiClock'; v: number }

/** The engine message for one MIDI message: its first three bytes as they came, and the input's place in the names sent (#792). */
export function forward(data: ArrayLike<number> | null, input = 0): MidiInMsg | null {
  if (!data || data.length === 0) return null
  return { t: 'midiIn', i: input, b: [data[0], data[1] ?? 0, data[2] ?? 0] }
}

/** The engine's code for a choice of master among the input `names`. */
export function clockCode(names: string[], choice: string): number {
  if (choice === 'auto') return -2
  return Math.max(-1, names.indexOf(choice))
}

let post: ((msg: MidiInMsg) => void) | undefined

/** Choose who masters the transport and tempo. */
export function setClock(choice: string): void {
  midi.clock = choice
  post?.({ t: 'midiClock', v: clockCode(midi.inputs, choice) })
}

let blink: ReturnType<typeof setTimeout> | undefined

/** Listen to every input `access` has, now and as devices come and go. */
export function listen(access: MIDIAccess, send: (msg: MidiInMsg) => void): void {
  post = send
  const attach = () => {
    const names: string[] = []
    access.inputs.forEach((input) => {
      if (input.state !== 'connected') return
      const at = names.length
      names.push(input.name ?? 'MIDI input')
      input.onmidimessage = (e) => {
        const msg = forward(e.data, at)
        if (!msg) return
        send(msg)
        // The clock's pulses (24 a beat) would keep the light on.
        if (e.data?.[0] === 0xf8) return
        midi.active = true
        clearTimeout(blink)
        blink = setTimeout(() => (midi.active = false), 120)
      }
    })
    midi.inputs = names
    post?.({ t: 'midiNames', names: names.join('\n') })
    post?.({ t: 'midiClock', v: clockCode(names, midi.clock) })
  }
  access.onstatechange = attach
  attach()
}

/** Ask for MIDI access (no SysEx) and forward what comes in; a refusal is kept in `midi.error`. */
export async function startMidi(send: (msg: MidiInMsg) => void): Promise<void> {
  if (!midi.supported) return
  try {
    listen(await navigator.requestMIDIAccess({ sysex: false }), send)
  } catch (e) {
    midi.error = e instanceof Error ? e.message : String(e)
  }
}
