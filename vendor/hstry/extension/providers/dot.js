// ChatGPT Dot rooms expose a read-only history separate from ordinary /c/ chats.
// Keep this projection provider-free: the caller owns the authenticated tab,
// account checks, cancellation, and the bounded same-origin GET transport.

import { toMs } from '../lib/common.js';

const DOT_ID = /^[A-Za-z0-9_-]+(?:~[A-Za-z0-9_-]+)?$/;
const PRINCIPAL = /^[A-Za-z0-9_-]{1,160}$/;
const PAGE_SIZE = 32;
const MAX_PAGES = 256;
const MAX_VISIBLE_BYTES = 8 * 1024 * 1024;
const MAX_SERIALIZED_BYTES = 14 * 1024 * 1024;
const MAX_TIMESTAMP = 253_402_300_799_999;

const record = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const principalId = (id) => typeof id === 'string' && PRINCIPAL.test(id);
const opaqueId = (id) => typeof id === 'string' && id.length <= 256 && DOT_ID.test(id);

function oversized() {
  return Object.assign(new Error('Dot history exceeds the safe packet size.'), {
    code: 'body_too_large',
  });
}

function parseIsoInstant(value) {
  // Date.parse accepts local times and normalizes impossible dates. The same
  // room must project the same chronology on every machine, or fail closed.
  const match =
    /^(\d{4})-(\d{2})-(\d{2})[Tt](?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:[Zz]|[+-]\d{2}:?\d{2})$/.exec(
      value,
    );
  if (!match) return null;
  const [, yearText, monthText, dayText] = match;
  const year = Number(yearText);
  const month = Number(monthText);
  const day = Number(dayText);
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const monthDays = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  if (month < 1 || month > 12 || day < 1 || day > monthDays[month - 1]) return null;
  return toMs(value);
}

function timestamp(value, { required = false } = {}) {
  if (value == null && !required) return null;
  let milliseconds;
  if (
    Array.isArray(value) &&
    value.length === 2 &&
    Number.isSafeInteger(value[0]) &&
    Number.isInteger(value[1]) &&
    value[1] >= 0 &&
    value[1] < 1_000_000_000
  ) {
    milliseconds = value[0] * 1000 + Math.floor(value[1] / 1_000_000);
  } else if (typeof value === 'number') {
    milliseconds = toMs(value);
  } else if (typeof value === 'string' && value.length <= 64) {
    milliseconds = parseIsoInstant(value);
  }
  if (!Number.isSafeInteger(milliseconds) || milliseconds < 0 || milliseconds > MAX_TIMESTAMP)
    throw new Error('Dot history timestamp could not be verified.');
  return milliseconds;
}

function visibleTitle(value) {
  if (typeof value !== 'string' || !value.trim()) return null;
  if (value.length > 512 || !value.isWellFormed())
    throw new Error('Dot display name is not valid.');
  return value;
}

function isHidden(value) {
  return (
    record(value) &&
    (value.hidden === true ||
      value.is_hidden === true ||
      value.visible === false ||
      value.is_visible === false ||
      value.is_visually_hidden_from_conversation === true ||
      (value.visibility != null && !['visible', 'public', 'ui'].includes(value.visibility)) ||
      ['analysis', 'confidence', 'justify', 'internal', 'hidden'].includes(value.channel))
  );
}

function candidateText(message) {
  const { content, metadata } = message;
  if (
    message.deleted_at != null ||
    message.is_deleted === true ||
    message.role !== 'user' ||
    !record(content) ||
    (message.recipient != null && message.recipient !== 'all') ||
    isHidden(message) ||
    isHidden(content) ||
    isHidden(metadata) ||
    typeof content.text !== 'string'
  )
    return null;
  if (
    ['tool', 'tool_result', 'reasoning', 'thoughts', 'widget', 'call_transcript'].some(
      (type) => content.type === type || content.content_type === type,
    )
  )
    return null;
  return /\S/.test(content.text) ? content.text : null;
}

function visibleText(message, text, role, createdAt) {
  if (text.length > MAX_VISIBLE_BYTES) throw oversized();
  if (!text.isWellFormed()) throw new Error('Dot visible text is not valid UTF-8.');
  return {
    role,
    content: text,
    createdAt,
    updatedAt: timestamp(message.updated_at),
    model: null,
    metadata: { id: message.id },
  };
}

export async function fetchDotConversation({ id, userId, accountId, read }) {
  if (
    !opaqueId(id) ||
    !principalId(userId) ||
    !principalId(accountId) ||
    typeof read !== 'function'
  )
    throw new Error('Dot capture identity is not valid.');
  const detail = await read('/backend-api/tbo/' + id);
  const roomId = detail?.messaging_room_id;
  if (detail?.id !== id || !opaqueId(roomId))
    throw new Error('Dot room identity could not be verified.');
  const roomPath = '/backend-api/messaging/rooms/' + roomId;
  const room = await read(roomPath);
  // This export projects a one-to-one room, not a multiparty roster. Room
  // account-user IDs are opaque and need not match the signed-in session ID.
  if (room?.id !== roomId || !Array.isArray(room.members) || room.members.length !== 2)
    throw new Error('Dot room members could not be verified.');

  const members = new Map();
  let hasSelectedDot = false;
  for (const member of room.members) {
    const isDot = member?.aeon_id != null;
    if (
      !opaqueId(member?.account_user_id) ||
      members.has(member.account_user_id) ||
      (isDot && (member.aeon_id !== id || hasSelectedDot))
    )
      throw new Error('Dot room has unverified or duplicate members.');
    if (isDot) hasSelectedDot = true;
    members.set(member.account_user_id, isDot ? 'assistant' : 'user');
  }
  if (!hasSelectedDot) throw new Error('Dot room does not identify the selected Dot.');

  const metadata = {
    externalId: 'dot:' + id,
    title: visibleTitle(detail.display_name) ?? visibleTitle(room.name) ?? 'Dot',
    createdAt: timestamp(detail.created_at),
    updatedAt: timestamp(detail.updated_at),
    model: null,
    provider: 'openai',
    metadata: {
      url: 'https://chatgpt.com/dots/' + id,
      accountId,
      capturePrincipal: [userId, accountId],
    },
  };
  const historyPath = roomPath + '/messages?limit=' + PAGE_SIZE;
  const batches = [];
  const seen = new Set();
  const encoder = new TextEncoder();
  let bytes = 0;
  let serialized = encoder.encode(JSON.stringify(metadata)).byteLength + 16;
  let omitted = 0;
  let before = null;
  let previousOldest = Infinity;

  for (let request = 0; request < MAX_PAGES; request++) {
    const page = await read(
      historyPath + (before === null ? '' : '&before=' + encodeURIComponent(before)),
    );
    if (
      !Array.isArray(page?.items) ||
      page.items.length > PAGE_SIZE ||
      (page.room_id != null && page.room_id !== roomId)
    )
      throw new Error('Dot history page could not be verified.');
    if (!page.items.length) {
      if (
        page.has_more === true ||
        page.hasMore === true ||
        (page.next_cursor != null && page.next_cursor !== '')
      )
        throw new Error('Dot history ended before the provider confirmed completion.');
      const messages = batches.reverse().flat();
      return { conversation: messages.length ? { ...metadata, messages } : null, omitted };
    }

    const batch = [];
    let oldest;
    let last = -Infinity;
    for (const message of page.items) {
      if (
        !opaqueId(message?.id) ||
        seen.has(message.id) ||
        (message.room_id != null && message.room_id !== roomId)
      )
        throw new Error('Dot history repeated or returned an invalid message identity.');
      const createdAt = timestamp(message.created_at, { required: true });
      if (createdAt < last || createdAt > previousOldest)
        throw new Error('Dot history pages have unverified chronological order.');
      oldest ??= createdAt;
      last = createdAt;
      seen.add(message.id);

      const role = members.get(message.account_user_id);
      const text = candidateText(message);
      // A partially matched capture is not a complete snapshot. The native
      // importer must never receive it as a replacement for a verified room.
      if (!role && text !== null)
        throw new Error('Dot room roster did not match a visible sender.');
      const item = role && text !== null ? visibleText(message, text, role, createdAt) : null;
      const attachments = message.content?.attachments;
      // Content-only export: do not copy or fetch file, link, call, or widget payloads.
      if (!item || (attachments != null && (!Array.isArray(attachments) || attachments.length)))
        omitted++;
      if (item) {
        bytes += encoder.encode(item.content).byteLength;
        if (bytes > MAX_VISIBLE_BYTES) throw oversized();
        serialized += encoder.encode(JSON.stringify(item)).byteLength + 1;
        if (serialized > MAX_SERIALIZED_BYTES) throw oversized();
        batch.push(item);
      }
    }
    batches.push(batch);
    // The observed API supplies oldest -> newest within a page, newest page
    // first. Even a partial page may have more history; the oldest ID is the
    // next cursor, including when that row has no capturable text.
    before = page.items[0].id;
    previousOldest = oldest;
  }
  throw new Error('Dot history reached the pagination safety limit.');
}
