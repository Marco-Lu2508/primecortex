// Notification hook for stream events. The desktop shell bridge
// registers the real implementation; elsewhere this is a no-op so
// importing sessions.js never pulls the whole bridge (and its cycle
// back through attachments.js) into plain web/test contexts.

let handler = () => {};

export function setNotifyHandler(fn) {
  handler = fn;
}

export function notifyTurn(chatId, kind) {
  try {
    handler(chatId, kind);
  } catch (_) {}
}
