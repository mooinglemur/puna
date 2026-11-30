// The chat input under a room's feed.
//
// Posts one line as one of the viewer's own slots. The line is not drawn here: the room broadcasts
// it, journals it, and it arrives in the feed like everybody else's. What this draws is the part the
// feed never carries, the room's private reply to the sender.
(function () {
  "use strict";

  var form = document.getElementById("journal-chat");
  var replies = document.getElementById("journal-replies");
  var replyText = document.getElementById("journal-reply-text");
  if (!form || !replies || !replyText) return;

  var text = form.elements.text;
  var slot = form.elements.slot;
  var send = form.querySelector("button[type=submit]");

  // Per room, by the feed's id, which is the only name for the room this page has.
  var KEY = "journal.chat-slot:" + form.getAttribute("action");
  var toggles = window.PunaToggles;

  // Only a slot still on offer: one released since it was remembered leaves the first selected.
  function restoreSlot() {
    if (slot.tagName !== "SELECT" || !toggles) return;
    var saved = toggles.recall(KEY);
    for (var i = 0; i < slot.options.length; i++) {
      if (slot.options[i].value === saved) slot.value = saved;
    }
  }

  function rememberSlot() {
    if (slot.tagName === "SELECT" && toggles) toggles.remember(KEY, slot.value);
  }

  // How long to go on asking about one line, and how long to leave a failed ask. The server holds
  // each ask open for seconds, so a wait is only wanted when one fails outright. Past the point at
  // which a line the orchestrator dropped is given up on, so the usual end is an answer.
  var GIVE_UP_MS = 180000;
  var RETRY_MS = 2000;

  // Bumped by every message, so a late answer can tell whether its own is still the one showing.
  var showing = 0;

  // `textContent`, always: these are the room's words, and some of them are other players'.
  function show(lines, ok) {
    showing++;
    replies.className = "chat-replies" + (ok ? "" : " refused");
    replyText.textContent = lines.join("\n");
    replies.hidden = !lines.length;
    replies.scrollTop = 0;
  }

  // What to do with an answer: the lines to show, and whether the box is done with its text.
  //
  // A line still in flight, or one that may have arrived, is done with: putting it back invites
  // sending it twice. A refused one is kept, because the next thing its author does is fix it.
  function outcome(answer) {
    if (answer.pending) {
      return { lines: ["Still waiting for the room…"], ok: true, clear: true, id: answer.id };
    }
    var lines = Array.isArray(answer.lines) ? answer.lines : [];
    if (answer.ok) return { lines: lines, ok: true, clear: true };
    return {
      lines: lines.length ? lines : ["That was not sent."],
      ok: false,
      clear: !!answer.uncertain
    };
  }

  var LOST = {
    ok: false,
    uncertain: true,
    lines: ["There is no answer from the room, so that may or may not have been sent."]
  };

  // Ask what became of a line until there is an answer or it is hopeless.
  function ask(id, until) {
    function again() {
      if (Date.now() >= until) return LOST;
      return new Promise(function (resolve) {
        setTimeout(resolve, RETRY_MS);
      }).then(function () {
        return ask(id, until);
      });
    }
    return fetch(form.getAttribute("action") + "/" + encodeURIComponent(id), {
      headers: { Accept: "application/json" },
      redirect: "manual"
    }).then(function (response) {
      // A rollout of the web tier answers badly for a moment; a line this session may not ask about
      // will not become one it may.
      if (response.status >= 500) return again();
      if (!response.ok) return LOST;
      return response.json().then(function (answer) {
        if (!answer.pending) return answer;
        return Date.now() >= until ? LOST : ask(id, until);
      });
    }, again);
  }

  // The answer to a line that outlasted its send, which is no longer what the page is about: named,
  // and never at the expense of a newer message.
  function follow(id, line, mine) {
    ask(id, Date.now() + GIVE_UP_MS)
      .catch(function () {
        return LOST;
      })
      .then(function (answer) {
        var result = outcome(answer);
        if (result.lines.length) {
          show(["> " + line].concat(result.lines), result.ok);
        } else if (showing === mine) {
          show([], true);
        }
        // Back for another try, unless something else has been started since.
        if (!result.clear && text.value === "") text.value = line;
      });
  }

  function submit(event) {
    event.preventDefault();
    var line = text.value;
    if (!line.trim() || send.disabled) return;

    send.disabled = true;
    // `manual`, because a session that expired answers with a redirect to a login this page cannot
    // follow, and the sentence for that is different from the one for a failure.
    fetch(form.getAttribute("action"), {
      method: "POST",
      headers: { Accept: "application/json" },
      redirect: "manual",
      body: new URLSearchParams({ slot: slot.value, text: line })
    })
      .then(function (response) {
        if (response.type === "opaqueredirect") {
          throw new Error("Your session has ended. Reload the page and sign in again.");
        }
        if (!response.ok) throw new Error("That was not sent. Reload the page and try again.");
        return response.json();
      })
      .then(outcome, function (error) {
        // `fetch` rejects with a TypeError the browser words for itself.
        var why = error instanceof TypeError ? "Puna could not be reached." : error.message;
        return { lines: [why], ok: false, clear: false };
      })
      .then(function (result) {
        show(result.lines, result.ok);
        // Only the line that was sent, never one typed while it was on its way.
        if (result.clear && text.value === line) text.value = "";
        send.disabled = false;
        if (result.id) follow(result.id, line, showing);
      });
  }

  restoreSlot();
  if (slot.tagName === "SELECT") slot.addEventListener("change", rememberSlot);
  form.addEventListener("submit", submit);
  replies.querySelector(".chat-dismiss").addEventListener("click", function () {
    show([], true);
    text.focus();
  });
  form.hidden = false;
})();
