// File RPCs have replies. Notifications (focus, dirty state, etc.) do not.
export function createRequests(post, failure, { ipcLimit, textLimit, zh }, timeout = 300_000) {
  const encoder = new TextEncoder();
  const pending = new Map();
  let sequence = 0;

  function finish(id, value, error) {
    const entry = pending.get(id);
    if (!entry) return; // Late or duplicate reply.
    pending.delete(id);
    clearTimeout(entry.timer);
    if (error) entry.reject(error);
    else entry.resolve(value);
  }

  async function request(op, path, fields = {}) {
    if (op === 'write') {
      const { content, bom, crlf } = fields;
      if (content.length > textLimit ||
          encoder.encode(crlf ? content.replaceAll('\n', '\r\n') : content).length +
            (bom ? 3 : 0) > textLimit) {
        throw new Error(zh ? '编辑后的文件超过大小限制' : 'Edited file exceeds the size limit');
      }
    }
    const id = ++sequence;
    const raw = JSON.stringify({ ...fields, id, op, path });
    if (encoder.encode(raw).length >= ipcLimit) {
      throw new Error(zh ? '编辑器请求过大' : 'Editor request is too large');
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const message = ['write', 'mkdir', 'create'].includes(op)
          ? (zh ? '操作超时，请在重试前检查远程文件' : 'Request timed out. Check the file before retrying.')
          : (zh ? '编辑器请求超时' : 'Editor request timed out');
        finish(id, null, new Error(message));
      }, timeout);
      pending.set(id, { resolve, reject, timer });
      try {
        post(raw);
      } catch (error) {
        finish(id, null, error);
      }
    });
  }

  function reply(replies) {
    for (const { id, value, error, kind } of replies)
      finish(id, value, error == null ? null : failure(error, kind));
  }

  function close() {
    for (const id of pending.keys())
      finish(id, null, new Error(zh ? '编辑器已关闭' : 'Editor closed'));
  }

  return { request, reply, close };
}
