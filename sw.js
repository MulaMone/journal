// Minimal service worker: required by Android Chrome/Samsung Internet to mint a WebAPK.
// Network-first for the page shell (falls back to cache offline); all other requests (Supabase, APIs) pass through untouched.
// Exception: the version-pinned chart library (hosted in this repo) is cached on install and served cache-first, so the Chart tab never waits on the network after a cold start.
var CACHE='edge-shell-v2';
var LIB=new URL('lightweight-charts.standalone.production.js',self.location).href;
self.addEventListener('install',function(e){
  self.skipWaiting();
  e.waitUntil(fetch(LIB).then(function(res){if(!res.ok)throw 0;return caches.open(CACHE).then(function(c){return c.put(LIB,res);});}).catch(function(){}));
});
self.addEventListener('activate',function(e){
  e.waitUntil(caches.keys().then(function(ks){return Promise.all(ks.filter(function(k){return k!==CACHE;}).map(function(k){return caches.delete(k);}));}).then(function(){return self.clients.claim();}));
});
self.addEventListener('fetch',function(e){
  var r=e.request;
  if(r.url===LIB){
    e.respondWith(caches.match(LIB).then(function(hit){
      return hit||fetch(r).then(function(res){
        if(res.ok){var copy=res.clone();caches.open(CACHE).then(function(c){c.put(LIB,copy);});}
        return res;
      });
    }));
    return;
  }
  if(r.mode!=='navigate')return;
  // Always ask GitHub whether the page changed (cache:'no-cache'): unchanged = a quick "not modified" and the saved copy is used,
  // changed = the new index.html on open. A plain fetch(r) let the browser reuse its copy for ~10 min, so the app opened on an old version.
  // A redirected answer can't be handed to a page load, so that case goes the normal way.
  e.respondWith(fetch(r.url,{cache:'no-cache',credentials:'same-origin'}).then(function(res){return res.redirected?fetch(r):res;}).catch(function(){return fetch(r);}).then(function(res){
    var copy=res.clone();caches.open(CACHE).then(function(c){c.put('./',copy);});
    return res;
  }).catch(function(){return caches.match('./');}));
});
// Notifications: tapping one opens/focuses Edge. The push handler is for server-sent alerts (payload {title,body,tag}); it sets the app-icon badge to the number of notifications still showing.
self.addEventListener('notificationclick',function(e){
  e.notification.close();
  e.waitUntil(self.clients.matchAll({type:'window',includeUncontrolled:true}).then(function(cs){
    for(var i=0;i<cs.length;i++){if('focus' in cs[i])return cs[i].focus();}
    return self.clients.openWindow('./');
  }));
});
self.addEventListener('push',function(e){
  var d={};
  try{d=e.data?e.data.json():{};}catch(x){d={body:e.data?e.data.text():''};}
  e.waitUntil(self.registration.showNotification(d.title||'Edge alert',{body:d.body||'',tag:d.tag||'edge-alert',renotify:true,data:{url:'./'}}).then(function(){
    return self.registration.getNotifications().then(function(n){try{if(self.navigator.setAppBadge)return self.navigator.setAppBadge(n.length);}catch(x){}});
  }));
});