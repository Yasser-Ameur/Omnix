// The title bar's Back and Forward: the sessions
// opened in this window, in order, as a browser keeps pages. Opening a
// session from anywhere but Back or Forward drops the forward half; a
// deleted session leaves the history so neither button lands on nothing.

export class SessionHistory {
  constructor() {
    this.stack = [];
    this.at = -1;
  }

  // A session opened by any path but Back or Forward.
  visit(id) {
    if (this.stack[this.at] === id) return;
    this.stack = this.stack.slice(0, this.at + 1);
    this.stack.push(id);
    this.at = this.stack.length - 1;
  }

  get canBack() {
    return this.at > 0;
  }

  get canForward() {
    return this.at < this.stack.length - 1;
  }

  // The session one step back, or null; the caller opens it.
  back() {
    if (!this.canBack) return null;
    this.at -= 1;
    return this.stack[this.at];
  }

  forward() {
    if (!this.canForward) return null;
    this.at += 1;
    return this.stack[this.at];
  }

  // A deleted session goes, and so does a repeat its removal leaves side
  // by side.
  drop(id) {
    const kept = [];
    let at = -1;
    this.stack.forEach((entry, i) => {
      if (entry !== id && kept[kept.length - 1] !== entry) kept.push(entry);
      if (i === this.at) at = kept.length - 1;
    });
    this.stack = kept;
    this.at = kept.length ? Math.max(0, at) : -1;
  }
}
