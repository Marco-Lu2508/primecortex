// Back and forward through the pages and chats of the app, like in a
// browser. core-views.js and sessions.js announce where the user is.
import { activateView } from "./core-views.js";
import { openSession } from "./sessions.js";
import { currentId, currentView } from "./state.js";

const MAX = 50;

/** Visited places with a position; pure, for the tests. */
class Trail {
  places = [];
  at = -1;
  visit(place) {
    const now = this.places[this.at];
    if (now && now.view === place.view && now.chat === place.chat) return;
    this.places = [...this.places.slice(0, this.at + 1), place].slice(-MAX);
    this.at = this.places.length - 1;
  }
  /** Move by one; null at either end. */
  go(step) {
    const to = this.places[this.at + step];
    if (!to) return null;
    this.at += step;
    return to;
  }
}

const trail = new Trail();
let moving = false;
document.addEventListener("pc:place", () => {
  // Which chat is open matters only on the chat page.
  if (!moving) trail.visit({ view: currentView, chat: currentView === "chat" ? currentId || "" : "" });
});

async function navigate(step) {
  const to = trail.go(step);
  if (!to) return;
  moving = true;
  try {
    activateView(to.view);
    if (to.chat && to.chat !== currentId) await openSession(to.chat);
  } finally {
    moving = false;
  }
}

export { Trail, navigate };
