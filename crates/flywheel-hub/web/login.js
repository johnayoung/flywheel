(function () {
  "use strict";
  var hash = window.location.hash;
  if (document.documentElement.hasAttribute("data-signed-in")) {
    window.location.replace("/" + hash);
    return;
  }
  var form = document.querySelector("form[action='/login']");
  if (form && hash) form.setAttribute("action", "/login" + hash);
})();
