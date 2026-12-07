(function () {
  var key = "keel-place:" + location.pathname;
  var raw = null;
  try { raw = sessionStorage.getItem(key); } catch (e) {}
  if (raw) {
    try {
      var saved = JSON.parse(raw);
      var board = document.querySelector(".board");
      if (board && saved.board != null) board.scrollLeft = saved.board;
      var cols = document.querySelectorAll(".col[data-state]");
      for (var i = 0; i < cols.length; i++) {
        var name = cols[i].getAttribute("data-state");
        if (saved.cols && saved.cols[name] != null) cols[i].scrollTop = saved.cols[name];
      }
      if (!board && saved.y != null) scrollTo(0, saved.y);
    } catch (e) {}
  }
  function snap() {
    var place = { y: scrollY, cols: {} };
    var board = document.querySelector(".board");
    if (board) place.board = board.scrollLeft;
    var cols = document.querySelectorAll(".col[data-state]");
    for (var i = 0; i < cols.length; i++) {
      place.cols[cols[i].getAttribute("data-state")] = cols[i].scrollTop;
    }
    try { sessionStorage.setItem(key, JSON.stringify(place)); } catch (e) {}
  }
  function busy() {
    var fields = document.querySelectorAll("textarea, input");
    for (var i = 0; i < fields.length; i++) {
      if (fields[i] === document.activeElement || fields[i].value) return true;
    }
    var picks = document.querySelectorAll("select");
    for (var j = 0; j < picks.length; j++) {
      if (picks[j] === document.activeElement || picks[j].selectedIndex > 0) return true;
    }
    return false;
  }
  var timer;
  function arm() { clearTimeout(timer); timer = setTimeout(tick, 30000); }
  function tick() {
    if (busy()) { arm(); return; }
    snap();
    location.reload();
  }
  addEventListener("pagehide", snap);
  addEventListener("focusout", arm);
  arm();
  var scroller = document.querySelector(".board");
  if (scroller) {
    var buttons = document.querySelectorAll("[data-nudge]");
    for (var b = 0; b < buttons.length; b++) {
      buttons[b].addEventListener("click", function () {
        var dir = Number(this.getAttribute("data-nudge")) || 0;
        scroller.scrollLeft += dir * columnStep(scroller);
      });
    }
    // Shift+scroll moves the columns. A plain wheel stays on the column.
    // Super and Command do not: the window manager takes Super, and Command zooms.
    scroller.addEventListener("wheel", function (event) {
      if (!event.shiftKey) return;
      var raw = event.deltaX !== 0 ? event.deltaX : event.deltaY;
      if (!raw) return;
      var delta = raw;
      if (event.deltaMode === 1) delta = raw * 40;
      else if (event.deltaMode === 2) delta = raw * (scroller.clientWidth || 0);
      scroller.scrollLeft += delta;
      event.preventDefault();
    }, { passive: false });
  }
  function columnStep(board) {
    var col = board.querySelector(".col");
    if (!col) return board.clientWidth || 0;
    var gap = parseFloat(getComputedStyle(board).columnGap) || 0;
    return col.getBoundingClientRect().width + gap;
  }
})();
