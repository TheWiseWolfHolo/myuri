'use strict'
const vscode = require('vscode')
const { spawn } = require('node:child_process')
const { randomUUID } = require('node:crypto')
const path = require('node:path')
const { applyOnce } = require('./selection')

function run(task) {
  const editor = vscode.window.activeTextEditor
  if (!editor || editor.selections.length !== 1 || editor.selection.isEmpty) {
    return vscode.window.showInformationMessage('请选择一段连续的文字')
  }
  const exe = vscode.workspace.getConfiguration('myuri').get('executable', '')
  if (!path.isAbsolute(exe) || path.basename(exe).toLowerCase() !== 'myuri.exe') {
    return vscode.commands.executeCommand('workbench.action.openSettings', 'myuri.executable')
  }
  const document = editor.document
  const range = editor.selection
  const version = document.version
  const text = document.getText(range)
  const id = randomUUID()
  const data = JSON.stringify({id, task, text}) + '\n'
  if (Buffer.byteLength(data) > 1048576) return vscode.window.showWarningMessage('选区过长，请缩小范围')
  const child = spawn(exe, ['editor'], {windowsHide:true, shell:false, stdio:['pipe','pipe','ignore']})
  const apply = applyOnce({editor, document, range, version, text}, () => vscode.window.activeTextEditor)
  let buffer = '', consumed = false, failed = false
  function report() {
    if (failed) return
    failed = true
    vscode.window.showWarningMessage('Myuri 连接中断，请核对操作结果。未自动重发。')
  }
  child.on('error', report)
  child.stdin.on('error', report)
  child.on('exit', code => { if (code) report() })
  child.stdout.setEncoding('utf8')
  child.stdout.on('data', async part => {
    if (consumed) return
    buffer += part
    if (Buffer.byteLength(buffer) > 1048576) {
      consumed = true
      child.stdin.end()
      return report()
    }
    if (!buffer.includes('\n')) return
    consumed = true
    let applied = false
    try {
      const reply = JSON.parse(buffer)
      if (task === 'polish' && reply.id === id && typeof reply.candidate === 'string' && reply.candidate.trim()) {
        applied = await apply(reply.candidate)
      }
    } catch {
      report()
    }
    child.stdin.end(JSON.stringify({id, applied}) + '\n')
    if (!applied) vscode.window.showInformationMessage('原文位置或版本已变化。请回到 Myuri 复制改稿。')
  })
  child.stdin.write(data)
}

exports.activate = function(context) {
  for (const task of ['polish','translate','explain','summarize']) {
    context.subscriptions.push(vscode.commands.registerCommand('myuri.' + task, () => run(task)))
  }
}
