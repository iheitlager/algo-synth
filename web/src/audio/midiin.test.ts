import { describe, expect, it, vi } from 'vitest'
import { forward, listen, midi } from './midiin'

describe('forward', () => {
  it('passes a message on as it came, three bytes', () => {
    expect(forward(new Uint8Array([0x90, 60, 100]))).toEqual({ t: 'midiIn', i: 0, b: [0x90, 60, 100] })
    // The input's place in the names sent, for the engine to tell a Push from an MPK (#792).
    expect(forward(new Uint8Array([0x90, 60, 100]), 2)).toEqual({ t: 'midiIn', i: 2, b: [0x90, 60, 100] })
    // Two-byte messages and anything longer: the engine reads the bytes, not this.
    expect(forward(new Uint8Array([0xd0, 5]))).toEqual({ t: 'midiIn', i: 0, b: [0xd0, 5, 0] })
    expect(forward(new Uint8Array([0xf8]))).toEqual({ t: 'midiIn', i: 0, b: [0xf8, 0, 0] })
    expect(forward(new Uint8Array([]))).toBeNull()
    expect(forward(null)).toBeNull()
  })
})

/** A MIDIAccess with the given inputs, enough for `listen`. */
function fakeAccess(names: string[]) {
  const inputs = new Map(names.map((name, i) => [String(i), { name, state: 'connected', onmidimessage: null as null | ((e: { data: Uint8Array }) => void) }]))
  return { inputs, onstatechange: null as null | (() => void) }
}

describe('listen', () => {
  it('forwards every input and lists them', () => {
    const access = fakeAccess(['MPK mini Plus Port 1', 'MPK mini Plus Port 2'])
    const post = vi.fn()
    listen(access as unknown as MIDIAccess, post)
    expect(midi.inputs).toEqual(['MPK mini Plus Port 1', 'MPK mini Plus Port 2'])
    access.inputs.get('0')!.onmidimessage!({ data: new Uint8Array([0xb0, 70, 21]) })
    access.inputs.get('1')!.onmidimessage!({ data: new Uint8Array([0x80, 60, 0]) })
    // The names go first, joined, for the engine to know a Push by (#792).
    expect(post.mock.calls[0][0]).toEqual({ t: 'midiNames', names: 'MPK mini Plus Port 1\nMPK mini Plus Port 2' })
    expect(post.mock.calls.slice(1).map((c) => [c[0].i, c[0].b])).toEqual([[0, [0xb0, 70, 21]], [1, [0x80, 60, 0]]])
    expect(midi.active).toBe(true)
  })

  it('follows devices coming and going', () => {
    const access = fakeAccess(['A', 'B'])
    listen(access as unknown as MIDIAccess, vi.fn())
    access.inputs.get('1')!.state = 'disconnected'
    access.onstatechange!()
    expect(midi.inputs).toEqual(['A'])
  })
})
