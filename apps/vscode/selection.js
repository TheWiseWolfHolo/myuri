'use strict'

exports.applyOnce = function({editor,document,range,version,text}, active) {
  let used = false
  return async function(candidate) {
    if (used) return false
    used = true
    if (active() !== editor || editor.document !== document || document.isClosed ||
        document.version !== version || editor.selections.length !== 1 ||
        !range.isEqual(editor.selection) || document.getText(range) !== text) return false
    return editor.edit(edit => edit.replace(range, candidate), {undoStopBefore:true, undoStopAfter:true})
  }
}
