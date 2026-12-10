/* Custom alert sandbox bootstrap (R25). The ONLY script that runs in the frame.
 *
 * Custom alerts are HTML and CSS with fields, never code: the markup is parsed into an inert
 * document, stripped of anything that runs, navigates or fetches, and only then are the
 * viewer's words written in as text (never as markup). The frame's CSP allows this script
 * by nonce alone, so a handler or script that slips past still cannot run.
 *
 * Kept in step with the engine's copy (crates/server/assets/alert-sandbox-bootstrap.js) and
 * with the save-time check (core alert.rs `check_custom_html`).
 */
;(function () {
  'use strict'
  var root = document.getElementById('fc-custom-root')
  var styleEl = document.getElementById('fc-custom-style')
  var PARENT = (function () {
    var a = document.documentElement.getAttribute('data-parent') || ''
    if (!a) a = new URLSearchParams(location.search).get('origin') || ''
    return /^https?:\/\/[^/?#\\]+$/.test(a) ? a : ''
  })()
  if (!PARENT || !root || !styleEl) return

  var MAX_HTML = 80000
  var MAX_CSS = 80000
  var MAX_EXPANDED = 200000
  var BANNED_TAGS = {
    script: 1,
    meta: 1,
    base: 1,
    form: 1,
    iframe: 1,
    frame: 1,
    frameset: 1,
    object: 1,
    embed: 1,
    link: 1,
    applet: 1,
    noscript: 1,
    noembed: 1,
    noframes: 1,
    xmp: 1,
    plaintext: 1,
    textarea: 1,
    title: 1,
    template: 1,
    math: 1,
    foreignobject: 1,
    use: 1,
    animate: 1,
    set: 1,
    animatemotion: 1,
    animatetransform: 1,
    input: 1,
    button: 1,
    select: 1,
    audio: 1,
    video: 1,
    source: 1,
    track: 1,
  }
  var BANNED_ATTRS = { srcdoc: 1, formaction: 1, action: 1, 'http-equiv': 1, ping: 1 }
  var CSS_VALUE_ATTRS = {
    mask: 1,
    'mask-image': 1,
    filter: 1,
    'clip-path': 1,
    fill: 1,
    stroke: 1,
    marker: 1,
    'marker-start': 1,
    'marker-mid': 1,
    'marker-end': 1,
    cursor: 1,
    'shape-outside': 1,
    'offset-path': 1,
    color: 1,
    'stop-color': 1,
    'flood-color': 1,
    'lighting-color': 1,
  }
  var URL_ATTRS = {
    href: 1,
    src: 1,
    'xlink:href': 1,
    poster: 1,
    data: 1,
    background: 1,
    srcset: 1,
    cite: 1,
    longdesc: 1,
    manifest: 1,
    icon: 1,
  }
  var HOSTS = [
    'static-cdn.jtvnw.net',
    'yt3.ggpht.com',
    'files.kick.com',
    'cdn.ferrocast.com',
    'cdn.discordapp.com',
  ]
  var done = false

  function isObj(v) {
    return typeof v === 'object' && v !== null && !Array.isArray(v)
  }
  function validFieldKey(k) {
    return typeof k === 'string' && /^[a-z][a-z0-9_]{0,39}$/.test(k)
  }
  function tokenAttrOk(n) {
    return (
      n === 'alt' ||
      n === 'title' ||
      n === 'aria-label' ||
      n === 'aria-description' ||
      n === 'aria-valuetext' ||
      n.indexOf('data-') === 0
    )
  }

  // The CSS canonicalizer below mirrors `packages/api/src/css-check.ts` and the engine's
  // `layer.rs`, so all three canonicalize and refuse exactly the same CSS.
  function isHexDigit(c) {
    return c !== undefined && /^[0-9a-fA-F]$/.test(c)
  }
  // Custom CSS is capped at 20,000 characters (code points), like the save-time check.
  var MAX_CSS_CHARS = 20000
  function isCssNonAsciiIdent(c) {
    var n = c.codePointAt(0) || 0
    return (
      n === 0xb7 ||
      (n >= 0xc0 && n <= 0xd6) ||
      (n >= 0xd8 && n <= 0xf6) ||
      (n >= 0xf8 && n <= 0x37d) ||
      (n >= 0x37f && n <= 0x1fff) ||
      n === 0x200c ||
      n === 0x200d ||
      n === 0x203f ||
      n === 0x2040 ||
      (n >= 0x2070 && n <= 0x218f) ||
      (n >= 0x2c00 && n <= 0x2fef) ||
      (n >= 0x3001 && n <= 0xd7ff) ||
      (n >= 0xf900 && n <= 0xfdcf) ||
      (n >= 0xfdf0 && n <= 0xfffd) ||
      n >= 0x10000
    )
  }
  function isCssIdentChar(c) {
    return c !== undefined && (/^[A-Za-z0-9_-]$/.test(c) || isCssNonAsciiIdent(c))
  }
  function isCssDigit(c) {
    return c !== undefined && c >= '0' && c <= '9'
  }
  // True when the text ends a number (1, 1.5, -2), not an identifier ending in a digit (a1).
  function cssEndsWithNumber(out) {
    var i = out.length - 1
    var digits = 0
    while (i >= 0 && (isCssDigit(out[i]) || out[i] === '.')) {
      if (isCssDigit(out[i])) digits += 1
      i -= 1
    }
    if (digits === 0) return false
    var prev = out[i]
    if (prev === undefined) return true
    if (prev === '-') return !(isCssIdentChar(out[i - 1]) || out[i - 1] === '\\')
    return !(isCssIdentChar(prev) || prev === '#' || prev === '@' || prev === '\\')
  }
  // Whether removing a comment would glue the text before it to the text after it into different
  // tokens (CSS Syntax 3, "serialization needs a comment"): identifier, number or hash followed by
  // an identifier, number, -, ( or %, and the like. Anywhere else the comment just vanishes.
  function commentNeedsSpace(out, next) {
    var last = out[out.length - 1]
    if (last === undefined || next === undefined) return false
    var nextIdentStart = /^[A-Za-z_\\]$/.test(next) || isCssNonAsciiIdent(next)
    var identLikeEnd = isCssIdentChar(last)
    if (identLikeEnd && (nextIdentStart || isCssDigit(next) || next === '-')) return true
    if (identLikeEnd && next === '(' && !cssEndsWithNumber(out)) return true
    if (cssEndsWithNumber(out) && (next === '%' || next === '.')) return true
    if ((last === '#' || last === '@') && (nextIdentStart || isCssDigit(next) || next === '-'))
      return true
    if ((last === '.' || last === '+') && isCssDigit(next)) return true
    return (
      (last === '/' && next === '*') ||
      (next === '>' && out[out.length - 2] === '-' && last === '-') ||
      (last === '!' && next === '-' && out[out.length - 2] === '<')
    )
  }
  function isCssSpace(c) {
    return c === ' ' || c === '\t' || c === '\n'
  }
  function asciiLower(s) {
    return s.replace(/[A-Z]/g, function (c) {
      return c.toLowerCase()
    })
  }
  function decodeCodePoint(hex) {
    var cp = parseInt(hex, 16)
    if (!isFinite(cp) || cp <= 0 || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) {
      return '�'
    }
    return String.fromCodePoint(cp)
  }
  function startsValidCssEscape(chars, i) {
    return chars[i] === '\\' && chars[i + 1] !== undefined && chars[i + 1] !== '\n'
  }
  function readCssEscapeRaw(chars, pos, rawOut) {
    if (!startsValidCssEscape(chars, pos.i)) return null
    rawOut.push('\\')
    pos.i += 1
    var hex = ''
    while (hex.length < 6 && isHexDigit(chars[pos.i])) {
      rawOut.push(chars[pos.i])
      hex += chars[pos.i]
      pos.i += 1
    }
    if (hex === '') {
      var ch = chars[pos.i]
      rawOut.push(ch)
      pos.i += 1
      return ch
    }
    if (isCssSpace(chars[pos.i])) {
      rawOut.push(chars[pos.i])
      pos.i += 1
    }
    return decodeCodePoint(hex)
  }
  function consumeCssIdent(chars, pos, rawOut) {
    var decoded = ''
    while (pos.i < chars.length) {
      var ch = readCssEscapeRaw(chars, pos, rawOut)
      if (ch !== null) {
        decoded += asciiLower(ch)
      } else if (isCssIdentChar(chars[pos.i])) {
        rawOut.push(chars[pos.i])
        decoded += asciiLower(chars[pos.i])
        pos.i += 1
      } else {
        break
      }
    }
    return decoded
  }
  // A comment becomes a space only where it separates two tokens that would otherwise merge;
  // `join` drops it entirely so `u/**/rl(` reads as `url(`.
  function stripCssComments(preprocessed, join) {
    if (preprocessed.indexOf('/*') === -1) return preprocessed
    var chars = Array.from(preprocessed)
    var out = []
    var pos = { i: 0 }
    var quote = null
    while (pos.i < chars.length) {
      var i = pos.i
      var c = chars[i]
      if (quote !== null) {
        out.push(c)
        pos.i += 1
        if (c === '\\') {
          if (pos.i < chars.length) {
            if (isHexDigit(chars[pos.i])) {
              var hexLen = 0
              while (hexLen < 6 && isHexDigit(chars[pos.i])) {
                out.push(chars[pos.i])
                pos.i += 1
                hexLen += 1
              }
              if (isCssSpace(chars[pos.i])) {
                out.push(chars[pos.i])
                pos.i += 1
              }
            } else {
              out.push(chars[pos.i])
              pos.i += 1
            }
          }
        } else if (c === quote || c === '\n') {
          quote = null
        }
        continue
      }
      if (c === '"' || c === "'") {
        quote = c
        out.push(c)
        pos.i += 1
      } else if (c === '/' && chars[i + 1] === '*') {
        var j = i + 2
        var closed = false
        while (j + 1 < chars.length) {
          if (chars[j] === '*' && chars[j + 1] === '/') {
            j += 2
            closed = true
            break
          }
          j += 1
        }
        if (closed) {
          if (!join && commentNeedsSpace(out, chars[j])) out.push(' ')
          pos.i = j
        } else {
          out.push('/', '*')
          pos.i += 2
        }
      } else if (
        c === '<' &&
        chars[i + 1] === '!' &&
        chars[i + 2] === '-' &&
        chars[i + 3] === '-'
      ) {
        out.push('<', '!', '-', '-')
        pos.i += 4
      } else if (c === '#' || c === '@' || isCssDigit(c)) {
        if (isCssDigit(c)) {
          while (isCssDigit(chars[pos.i])) {
            out.push(chars[pos.i])
            pos.i += 1
          }
          if (chars[pos.i] === '.' && isCssDigit(chars[pos.i + 1])) {
            out.push('.')
            pos.i += 1
            while (isCssDigit(chars[pos.i])) {
              out.push(chars[pos.i])
              pos.i += 1
            }
          }
        } else {
          out.push(c)
          pos.i += 1
        }
        consumeCssIdent(chars, pos, out)
      } else if (isCssIdentChar(c) || startsValidCssEscape(chars, i)) {
        var ident = consumeCssIdent(chars, pos, out)
        if (ident === 'url' && chars[pos.i] === '(') {
          out.push('(')
          pos.i += 1
          var k = pos.i
          while (isCssSpace(chars[k])) k += 1
          if (chars[k] !== '"' && chars[k] !== "'") {
            while (pos.i < chars.length) {
              var u = chars[pos.i]
              out.push(u)
              pos.i += 1
              if (u === '\\') {
                if (pos.i < chars.length && chars[pos.i] !== '\n') {
                  out.push(chars[pos.i])
                  pos.i += 1
                }
              } else if (u === ')') {
                break
              }
            }
          }
        }
      } else {
        out.push(c)
        pos.i += 1
      }
    }
    return out.join('')
  }
  // A string escape that re-serializes a character which would break a CSS string token.
  function cssStringEscape(c) {
    if (c === '\n' || c === '\r' || c === '\f') return '\\A '
    if (c === '"') return '\\22 '
    if (c === "'") return '\\27 '
    if (c === '\\') return '\\5C '
    return null
  }
  // With keep, an escape inside a string that decodes to a newline, quote or backslash is written
  // back as \A , \22 , \27  or \5C  (a raw newline or quote would make the string invalid).
  function decodeCssEscapes(src, keep) {
    if (src.indexOf('\\') === -1) return src
    var chars = Array.from(src)
    var out = ''
    var quote = null
    var i = 0
    while (i < chars.length) {
      var c = chars[i]
      if (c !== '\\') {
        if (quote !== null) {
          if (c === quote || c === '\n') quote = null
        } else if (c === '"' || c === "'") {
          quote = c
        }
        out += c
        i += 1
        continue
      }
      if (i + 1 >= chars.length) {
        out += '\\'
        i += 1
        continue
      }
      if (chars[i + 1] === '\n') {
        i += 2
        continue
      }
      var decoded
      if (isHexDigit(chars[i + 1])) {
        i += 1
        var hex = ''
        while (hex.length < 6 && isHexDigit(chars[i])) {
          hex += chars[i]
          i += 1
        }
        if (isCssSpace(chars[i])) i += 1
        decoded = decodeCodePoint(hex)
      } else {
        decoded = chars[i + 1]
        i += 2
      }
      var esc = keep && quote !== null ? cssStringEscape(decoded) : null
      out += esc !== null ? esc : decoded
    }
    return out
  }
  function preprocessCss(text) {
    return text.replace(/\r\n|\r|\f/g, '\n').replace(/\0/g, '�')
  }
  function cssPass(text, keep, join) {
    return decodeCssEscapes(stripCssComments(preprocessCss(text), join), keep)
  }
  function canonicalizeView(css, keep, join) {
    var cur = css
    for (var pass = 0; pass < 3; pass++) {
      var next = cssPass(cur, keep, join)
      if (next === cur) return next
      cur = next
    }
    // A decoded \D or \C can still be a raw CR/FF here; normalize once more so it is stable.
    return preprocessCss(cur)
  }
  // The stored/rendered form: string escapes kept, comments spaced.
  function canonicalizeCss(css) {
    return canonicalizeView(css, true, false)
  }
  // The canonical text with its four string escapes turned back into the characters they stand for.
  function undoStringEscapes(canon) {
    var map = { 'A ': '\n', '22 ': '"', '27 ': "'", '5C ': '\\' }
    return canon.replace(/\\(A |22 |27 |5C )/g, function (_m, e) {
      return map[e]
    })
  }
  function onlyStringEscapesRemain(canon) {
    var chars = Array.from(canon)
    var quote = null
    var i = 0
    while (i < chars.length) {
      var c = chars[i]
      if (c === '\\') {
        var rest = chars.slice(i + 1, i + 4).join('')
        var esc = null
        var all = ['A ', '22 ', '27 ', '5C ']
        for (var e = 0; e < all.length; e++) {
          if (rest.indexOf(all[e]) === 0) {
            esc = all[e]
            break
          }
        }
        if (esc === null || quote === null) return false
        i += 1 + esc.length
        continue
      }
      if (quote !== null) {
        if (c === quote || c === '\n') quote = null
      } else if (c === '"' || c === "'") {
        quote = c
      }
      i += 1
    }
    return true
  }
  // Every url( must open a data:image/ picture; at most one opening quote is skipped.
  function isCssControlChar(c) {
    var n = c.charCodeAt(0)
    return n <= 0x1f || n === 0x7f
  }
  function isCssSpaceChar(c) {
    return c === ' ' || c === '\t' || c === '\n' || c === '\r' || c === '\f'
  }
  // Checks every url( in the stored CSS the way a browser tokenizes it. A quoted url("...") must
  // hold a string that starts with data:image/. An unquoted one ends at ) and must start with
  // data:image/ too, and may not hold a quote, (, a backslash, a control character or inner
  // whitespace (a bad url). url( inside a string is plain text.
  function storedUrlsOk(canon) {
    var chars = Array.from(canon)
    var i = 0
    while (i < chars.length) {
      var c = chars[i]
      if (c === '"' || c === "'") {
        var j = i + 1
        while (j < chars.length && chars[j] !== c && chars[j] !== '\n')
          j += chars[j] === '\\' ? 2 : 1
        i = chars[j] === c ? j + 1 : j
      } else if (
        chars
          .slice(i, i + 4)
          .join('')
          .toLowerCase() === 'url('
      ) {
        i += 4
        while (isCssSpaceChar(chars[i])) i += 1
        var value = ''
        var q = chars[i]
        if (q === '"' || q === "'") {
          i += 1
          while (i < chars.length && chars[i] !== q && chars[i] !== '\n') {
            value += chars[i]
            i += 1
          }
          if (chars[i] !== q) return false
          value = undoStringEscapes(value)
          i += 1
          while (isCssSpaceChar(chars[i])) i += 1
          if (chars[i] !== ')') return false
        } else {
          for (;;) {
            var ch = chars[i]
            if (ch === undefined) return false
            if (ch === ')') break
            if (isCssSpaceChar(ch)) {
              while (isCssSpaceChar(chars[i])) i += 1
              if (chars[i] !== ')') return false
              break
            }
            if (ch === '"' || ch === "'" || ch === '(' || ch === '\\' || isCssControlChar(ch))
              return false
            value += ch
            i += 1
          }
        }
        if (!asciiLower(value).startsWith('data:image/')) return false
        i += 1
      } else {
        i += 1
      }
    }
    return true
  }
  function onlyDataImageUrls(lower) {
    var rest = lower
    var at = rest.indexOf('url(')
    while (at !== -1) {
      var afterOpen = rest.slice(at + 4)
      var inner = afterOpen.replace(/^[ \t\n\r\f]+/, '')
      if (inner.charAt(0) === '"' || inner.charAt(0) === "'") inner = inner.slice(1)
      if (inner.indexOf('data:image/') !== 0) return false
      rest = afterOpen
      at = rest.indexOf('url(')
    }
    return true
  }
  var BLOCKED_CSS = [
    '@import',
    'expression(',
    'javascript:',
    '-moz-binding',
    'behavior:',
    'image-set(',
    'src(',
    'image(',
  ]
  function cssBlocked(decoded, allowDataImageUrl) {
    var l = asciiLower(decoded)
    for (var i = 0; i < BLOCKED_CSS.length; i++) if (l.indexOf(BLOCKED_CSS[i]) !== -1) return true
    if (l.indexOf('url(') !== -1) {
      if (!allowDataImageUrl) return true
      if (!onlyDataImageUrls(l)) return true
    }
    return false
  }
  // allowDataImageUrl is true for a stylesheet or style attribute (string escapes are kept) and
  // false for an SVG presentation attribute value (fully decoded, no url()).
  function checkAndCanonicalizeCss(css, allowDataImageUrl) {
    if (typeof css !== 'string' || Array.from(css).length > MAX_CSS_CHARS) return null
    var canon = allowDataImageUrl ? canonicalizeCss(css) : canonicalizeView(css, false, false)
    if (Array.from(canon).length > MAX_CSS_CHARS) return null
    if (canon.indexOf('/*') !== -1) return null
    if (allowDataImageUrl ? !onlyStringEscapesRemain(canon) : canon.indexOf('\\') !== -1)
      return null
    // The stored form must be a fixed point, or saving and rendering it again would change it.
    if (cssPass(canon, allowDataImageUrl, false) !== canon) return null
    if (allowDataImageUrl && !storedUrlsOk(canon)) return null
    var decoded = allowDataImageUrl ? canonicalizeView(css, false, false) : canon
    if (decoded.indexOf('/*') !== -1 || decoded.indexOf('\\') !== -1) return null
    // The stored text itself is checked too: the over-decoded view can read an escaped quote as
    // closing a string and then see a comment where the browser sees live CSS.
    if (cssBlocked(undoStringEscapes(canon), allowDataImageUrl)) return null
    if (cssBlocked(decoded, allowDataImageUrl)) return null
    if (cssBlocked(canonicalizeView(css, false, true), allowDataImageUrl)) return null
    return canon
  }
  function isFragmentUrlOnly(value) {
    return /^[ \t\n\f\r]*url\([ \t\n\f\r]*(["']?)#[A-Za-z0-9_:-]+\1[ \t\n\f\r]*\)[ \t\n\f\r]*$/i.test(
      String(value),
    )
  }
  function urlOk(value) {
    var v = String(value).trim().toLowerCase()
    // eslint-disable-next-line no-control-regex
    if (/[\s\u0000-\u001f\u007f\\]/.test(v)) return false
    // Entities only matter where a scheme could hide; signed picture links carry &.
    if (v.indexOf('&') !== -1 && v.indexOf('https://') !== 0) return false
    if (v.charAt(0) === '#') return true
    var m = /^data:image\/(png|jpeg|gif|webp|avif);/.exec(v)
    if (m) return true
    if (v.indexOf('https://') === 0) {
      var host = v.slice(8).split(/[/?#]/)[0]
      return HOSTS.indexOf(host) !== -1
    }
    return false
  }

  function sanitize(node, isRoot) {
    var kids = Array.prototype.slice.call(node.childNodes)
    for (var i = 0; i < kids.length; i++) {
      var c = kids[i]
      if (c.nodeType === 8) {
        node.removeChild(c)
        continue
      }
      if (c.nodeType !== 1) continue
      var name = (c.localName || '').toLowerCase()
      if (BANNED_TAGS[name]) {
        node.removeChild(c)
        continue
      }
      if (name === 'style') {
        if (!isRoot || c.namespaceURI !== 'http://www.w3.org/1999/xhtml') {
          node.removeChild(c)
          continue
        }
        sanitize(c, false)
        var styleKids = Array.prototype.slice.call(c.childNodes)
        for (var sk = 0; sk < styleKids.length; sk++) {
          if (styleKids[sk].nodeType !== 3) c.removeChild(styleKids[sk])
        }
        var rawCss = c.textContent || ''
        var canonStyle = rawCss.indexOf('<') !== -1 ? null : checkAndCanonicalizeCss(rawCss, true)
        if (canonStyle === null || canonStyle.indexOf('<') !== -1) {
          node.removeChild(c)
          continue
        }
        c.textContent = canonStyle
      }
      var attrs = Array.prototype.slice.call(c.attributes)
      for (var j = 0; j < attrs.length; j++) {
        var origName = attrs[j].name
        var an = origName.toLowerCase()
        var av = attrs[j].value
        var drop = false
        if (an.indexOf('on') === 0 || BANNED_ATTRS[an]) drop = true
        else if (an === 'style') {
          var canonAttr = checkAndCanonicalizeCss(av, true)
          if (canonAttr === null) drop = true
          else if (canonAttr !== av) c.setAttribute(origName, canonAttr)
        } else {
          if (av.toLowerCase().indexOf('url(') !== -1 && !isFragmentUrlOnly(av)) {
            drop = true
          } else if (URL_ATTRS[an]) {
            drop = !urlOk(av)
          } else if (CSS_VALUE_ATTRS[an]) {
            if (!isFragmentUrlOnly(av)) {
              var canonPres = checkAndCanonicalizeCss(av, false)
              if (canonPres === null) drop = true
              else if (canonPres !== av) c.setAttribute(origName, canonPres)
            }
          }
        }
        if (drop) c.removeAttribute(origName)
      }
      if (name !== 'style') sanitize(c, false)
    }
  }

  function fillTokens(text, map, budget) {
    return text.replace(/\{\{?([a-zA-Z0-9_:]+)(?:\|([^}]*))?\}?\}/g, function (full, nm, filt) {
      if (full.indexOf('{{') === 0) return full.slice(1, -1)
      var out = ''
      if (Object.prototype.hasOwnProperty.call(map, nm) && map[nm] !== '') out = map[nm]
      else if (filt && filt.indexOf('default:') === 0)
        out = filt.slice(8).replace(/^["']|["']$/g, '')
      if (out.length > budget.left) out = out.slice(0, Math.max(0, budget.left))
      budget.left -= out.length
      return out
    })
  }
  function substitute(node, map, budget, inStyle) {
    if (inStyle) return
    for (var c = node.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 3) {
        c.nodeValue = fillTokens(c.nodeValue || '', map, budget)
      } else if (c.nodeType === 1) {
        var name = (c.localName || '').toLowerCase()
        if (name === 'style') continue
        var attrs = Array.prototype.slice.call(c.attributes)
        for (var j = 0; j < attrs.length; j++) {
          var an = attrs[j].name.toLowerCase()
          if (tokenAttrOk(an))
            c.setAttribute(attrs[j].name, fillTokens(attrs[j].value, map, budget))
        }
        substitute(c, map, budget, false)
      }
    }
  }

  function safeCssVal(v) {
    var s = String(v == null ? '' : v)
    if (s.length > 500 || /[\\/*;{}<>()"'`\n\r]/.test(s)) return ''
    if (/url|image-set|src|expression|@import|javascript/i.test(s)) return ''
    return s
  }

  function validate(msg) {
    if (!isObj(msg) || msg.type !== 'ferro-custom-alert') return null
    var p = msg.payload
    if (!isObj(p) || typeof p.html !== 'string' || p.html.length > MAX_HTML) return null
    if (typeof p.css !== 'string' || p.css.length > MAX_CSS || !isObj(p.vars) || !isObj(p.fields))
      return null
    return p
  }

  function render(p) {
    var map = Object.create(null)
    var k
    for (k in p.vars)
      if (Object.prototype.hasOwnProperty.call(p.vars, k) && typeof p.vars[k] === 'string')
        map[k] = p.vars[k]
    var docStyle = document.documentElement.style
    for (k in p.fields) {
      if (!Object.prototype.hasOwnProperty.call(p.fields, k) || !validFieldKey(k)) continue
      var fv = p.fields[k]
      if (typeof fv !== 'string' && typeof fv !== 'number' && typeof fv !== 'boolean') continue
      map[k] = String(fv)
      var sv = safeCssVal(fv)
      if (sv !== '') docStyle.setProperty('--field-' + k, sv)
    }
    var canonCss = checkAndCanonicalizeCss(p.css, true)
    styleEl.textContent = canonCss !== null ? canonCss : ''
    // An inert document: nothing in it runs or loads until it is cleaned and adopted.
    var body = new DOMParser().parseFromString('<!doctype html><body>' + p.html, 'text/html').body
    sanitize(body, true)
    substitute(body, map, { left: MAX_EXPANDED }, false)
    while (root.firstChild) root.removeChild(root.firstChild)
    while (body.firstChild) {
      var n = body.firstChild
      body.removeChild(n)
      root.appendChild(document.importNode(n, true))
    }
  }

  function onMessage(ev) {
    if (done || ev.source !== window.parent || ev.origin !== PARENT) return
    var p = validate(ev.data)
    if (!p) return
    done = true
    window.removeEventListener('message', onMessage)
    render(p)
    window.parent.postMessage(
      { type: 'ferro-custom-alert-rendered', id: String(p.alert_id || '') },
      PARENT,
    )
  }
  window.addEventListener('message', onMessage)
  window.parent.postMessage({ type: 'ferro-custom-alert-ready' }, PARENT)
})()
