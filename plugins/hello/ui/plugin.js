// Hello's desktop bundle. The desktop's plugin host (ui/js/plugins.js in
// apps/omnix-desktop) runs this one self-contained module in a sandboxed
// frame of its own for each thing it draws: a hidden main frame for the
// actions and /hello, one for the sidebar section, one for the pane, one
// for the settings panel and one per echo in the transcript. Each frame
// imports it afresh, so module state is that frame's alone; the frames
// share what they must through `api.send` and `api.onMessage`. Nothing
// here can reach the server or the page any other way than `api`. A
// plugin in its own repository starts from this file.

// The greeting route, as the sidebar, the pane and the actions show it.
async function greet(api, name = "you") {
  const answer = await api.request("GET", `greet?name=${encodeURIComponent(name)}`);
  return answer?.greeting ?? "";
}

// The greeting lines this frame draws; an action or /hello, which run in
// the main frame, sends its answer to every frame, which writes it into
// its lines and counts one more greeting, so each click shows.
const lines = new Set();
let greets = 0;
const show = (text) => {
  greets += 1;
  lines.forEach((line) => (line.textContent = text));
  showCount();
};
const say = (api, text) => api.send({ greeting: text });

function greeting(el, api) {
  const line = document.createElement("p");
  line.className = "hello-line";
  lines.add(line);
  el.appendChild(line);
  return greet(api).then((text) => {
    line.textContent = text;
  });
}

// The echoes seen since the frame opened: one `on` hears live, in any
// session the app has open (in dev mode only the one on screen), and one a
// transcript frame drew, a replayed one included, which that frame sends.
// Each counts once by its `id`, however often a session replays it and
// whether it was heard, drawn or both; an item from before echoes had ids
// counts each time it is seen.
let echoes = 0;
const countedIds = new Set();
const countEcho = (data) => {
  if (typeof data?.id === "string") {
    if (countedIds.has(data.id)) return;
    countedIds.add(data.id);
  }
  echoes += 1;
  showCount();
};
const counters = new Set();
const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;
const showCount = () =>
  counters.forEach((el) => {
    el.textContent = `${plural(greets, "greeting", "greetings")}, ${plural(echoes, "echo seen", "echoes seen")}`;
  });

// The count under a greeting line, in the quieter ink.
function withCount(el, api) {
  const done = greeting(el, api);
  const count = document.createElement("p");
  count.className = "hello-count";
  counters.add(count);
  el.appendChild(count);
  showCount();
  return done;
}

window.omnix.plugins.register({
  id: "hello",
  sidebar: {
    title: "Hello",
    render: (el, api) => withCount(el, api),
  },
  pane: {
    title: "Hello",
    render: (el, api) => withCount(el, api),
  },
  headerActions: [{ label: "Say hello", icon: "assets/smile.svg", run: async (api) => say(api, await greet(api)) }],
  // A draft in the composer, which the user still sends themselves.
  composerActions: [{ label: "Greet", icon: "assets/spark.svg", run: async (api) => api.composer.set(await greet(api)) }],
  slashCommands: [
    {
      name: "hello",
      description: "Greet someone by name",
      run: async (args, api) => say(api, await greet(api, args.trim() || "you")),
    },
  ],
  renderers: {
    "hello.echoed": (data, el, api) => {
      api.send({ echo: data });
      el.classList.add("hello-echoed");
      el.textContent = `Hello echoed: ${typeof data?.text === "string" ? data.text : ""}`;
    },
  },
  async settings(el, api) {
    const form = document.createElement("div");
    form.className = "hello-settings";
    const label = document.createElement("label");
    label.textContent = "Greeting";
    const input = document.createElement("input");
    input.name = "greeting";
    label.appendChild(input);
    // `dialog-button` is the app's own button; a bundle may use the app's
    // classes and tokens, which its frame carries, so it reads as part of
    // the window. A sandboxed frame submits no form, so Save is a click
    // and Enter in the field.
    const save = document.createElement("button");
    save.type = "button";
    save.className = "dialog-button";
    save.textContent = "Save";
    const preview = document.createElement("p");
    preview.className = "hello-preview";
    form.append(label, save, preview);
    el.appendChild(form);

    const refresh = async () => {
      const settings = await api.request("GET", "settings");
      input.value = settings?.greeting ?? "";
      preview.textContent = await greet(api);
    };
    const submit = async () => {
      try {
        await api.request("POST", "settings", { greeting: input.value });
        await refresh();
      } catch (err) {
        preview.textContent = err?.reason ?? String(err);
      }
    };
    save.addEventListener("click", submit);
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") submit();
    });
    await refresh();
  },
  // Every frame hears the echoes and the greetings for its own count.
  activate(api) {
    api.on("hello.echoed", (data) => countEcho(data));
    api.onMessage((message) => {
      if (message?.echo) countEcho(message.echo);
      if (typeof message?.greeting === "string") show(message.greeting);
    });
  },
});
