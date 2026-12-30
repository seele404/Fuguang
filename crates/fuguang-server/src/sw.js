self.addEventListener('install',e=>e.waitUntil(self.skipWaiting()))
self.addEventListener('activate',e=>e.waitUntil(self.clients.claim()))
// 分享先存入本机，鉴权及失败重试由前台页面处理。
self.addEventListener('fetch',e=>{
 const r=e.request
 if(r.method==='POST' && new URL(r.url).pathname==='/share'){
 e.respondWith((async()=>{
 const key='/pending/'+crypto.randomUUID()
 const cache=await caches.open('shares')
 await cache.put(key,new Response(await r.formData()))
 return Response.redirect('/?share='+encodeURIComponent(key),303)
 })())
 }
})