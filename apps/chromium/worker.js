const actions = {translate: '翻译选区', explain: '解释选区', summarize: '总结选区'}
chrome.runtime.onInstalled.addListener(() => {
  for (const [id, title] of Object.entries(actions)) chrome.contextMenus.create({id, title, contexts:['selection']})
})
chrome.contextMenus.onClicked.addListener(({menuItemId:task,selectionText:text}) => {
  if (!Object.hasOwn(actions,task) || !text?.trim()) return
  const message = {id:crypto.randomUUID(), task, text}
  if (new TextEncoder().encode(JSON.stringify(message)).length > 1048576) {
    chrome.action.setBadgeText({text:'过长'})
    chrome.action.setTitle({title:'选区超过 1 MiB，请缩小范围'})
    return
  }
  chrome.action.setBadgeText({text:''})
  chrome.action.setTitle({title:'Myuri 缪里'})
  chrome.runtime.sendNativeMessage('com.myuri.selection',message, reply => {
    if (chrome.runtime.lastError || reply?.id !== message.id) {
      chrome.action.setBadgeText({text:'!'})
      chrome.action.setTitle({title:'未能确认 Myuri 响应，请检查本机接入配置'})
    }
  })
})
