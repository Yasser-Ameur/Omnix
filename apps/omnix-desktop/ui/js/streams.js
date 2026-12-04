// Which sessions keep an event stream open. The session
// on screen always does. In the app (`keepBusy`) a session off screen keeps
// its stream while it runs or waits, or while a plugin takes session items
// (`wantsAll`), so its items still move the mascot and the tray and its
// routine notices arrive; a session that starts running again off screen,
// one this client followed before, gets its stream back from the last
// numbered item it saw (`note`; the header and `stream.lagged` carry no
// `seq` and never move it). A stream closes only once its turn's
// `turn.done` came through it, or `GRACE_MS` after the row went idle, since
// the firehose's idle row can arrive before that item. Dev mode keeps only
// the session on screen (a browser allows six connections per origin).
//
// `open(id, after)` opens a stream and answers its AbortController.

export const GRACE_MS = 1000;

export class StreamKeeper {
  constructor({ open, keepBusy, wantsAll = () => false, timers = globalThis }) {
    Object.assign(this, { open, keepBusy, wantsAll, timers });
    this.seqs = new Map();
    this.streams = new Map();
    this.rows = new Map();
    this.ended = new Set();
    this.waiting = new Map();
    this.active = null;
  }

  has(id) {
    return this.streams.has(id);
  }

  // An item of `id`'s stream: a numbered one moves where a resume starts.
  note(id, seq) {
    if (seq != null && seq > (this.seqs.get(id) ?? -1)) this.seqs.set(id, seq);
  }

  follow(id, after) {
    this.note(id, after);
    if (this.streams.has(id)) return;
    this.streams.set(id, this.open(id, after));
  }

  // `stream`, `id`'s, ended or never started (its open rejected): it is
  // forgotten, so the next show or run opens a fresh one.
  failed(id, stream) {
    if (this.streams.get(id) === stream) this.streams.delete(id);
  }

  // `id` is the session on screen: it follows from `after`, and every other
  // stream is let go where nothing keeps it.
  show(id, after) {
    this.active = id;
    this.follow(id, after);
    for (const other of [...this.streams.keys()]) if (other !== id) this.release(other);
  }

  // A firehose row.
  row(row) {
    this.rows.set(row.id, row);
    if (busy(row)) {
      this.ended.delete(row.id);
      this.cancelWait(row.id);
      const after = this.seqs.get(row.id);
      if (this.keepBusy && row.id !== this.active && after !== undefined) this.follow(row.id, after);
    } else if (this.streams.has(row.id)) {
      this.release(row.id);
    }
  }

  // A `turn.done` came through `id`'s stream.
  turnDone(id) {
    this.ended.add(id);
    if (this.waiting.has(id)) {
      this.cancelWait(id);
      this.release(id);
    }
  }

  release(id) {
    if (id === this.active || !this.streams.has(id)) return;
    const row = this.rows.get(id);
    if (this.keepBusy && (busy(row) || this.wantsAll())) return;
    if (this.keepBusy && row && !this.ended.has(id)) {
      // Idle, its `turn.done` not through yet: wait for it, a moment.
      if (!this.waiting.has(id)) {
        this.waiting.set(id, this.timers.setTimeout(() => {
          this.waiting.delete(id);
          this.ended.add(id);
          this.release(id);
        }, GRACE_MS));
      }
      return;
    }
    this.streams.get(id).abort();
    this.streams.delete(id);
  }

  cancelWait(id) {
    if (!this.waiting.has(id)) return;
    this.timers.clearTimeout(this.waiting.get(id));
    this.waiting.delete(id);
  }
}

function busy(row) {
  return !!(row?.running || row?.awaiting);
}
