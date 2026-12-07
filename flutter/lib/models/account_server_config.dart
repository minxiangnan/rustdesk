import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:http/http.dart' as http;

import '../common.dart';
import '../consts.dart';
import 'platform_model.dart';

const _kPublicApiServer = 'https://admin.rustdesk.com';
const _kIdPort = 21116;
const _kRelayPort = 21117;

/// Whether the sign-in asks for the server address. A build that hides the
/// server settings keeps the servers it was made with.
bool accountServerFieldShown() =>
    !isWeb && bind.mainGetBuildinOption(key: kOptionHideServerSetting) != 'Y';

/// The address to show in the field: the account server in use, or nothing
/// while the device is still on the public servers.
Future<String> accountServerFieldValue() async {
  final api = await bind.mainGetApiServer();
  return api == _kPublicApiServer ? '' : api;
}

/// The typed address as a URL: `rd.example.net` is `https://rd.example.net`.
/// Null when nothing usable was typed.
String? normalizeAccountServerUrl(String input) {
  var url = input.trim();
  if (url.isEmpty) return null;
  if (!url.contains('://')) {
    // 21114 is the API's own plain-http port. The client rewrites
    // https on 21114 to 443, so the address is taken as http there.
    final port = Uri.tryParse('https://$url')?.port;
    url = port == 21114 ? 'http://$url' : 'https://$url';
  }
  while (url.endsWith('/')) {
    url = url.substring(0, url.length - 1);
  }
  final uri = Uri.tryParse(url);
  if (uri == null ||
      uri.host.isEmpty ||
      (uri.scheme != 'http' && uri.scheme != 'https')) {
    return null;
  }
  return url;
}

/// After a sign-in, sets the ID server, relay server and key that the account
/// server hands out, then checks that this device reaches the ID server and
/// the relay. Never throws: the sign-in itself has already succeeded.
Future<void> applyAccountServerConfig() async {
  if (!accountServerFieldShown()) return;
  try {
    await _apply();
  } catch (e) {
    debugPrint('account server config: $e');
  }
}

Future<void> _apply() async {
  final api = await bind.mainGetApiServer();
  final apiUri = Uri.tryParse(api);
  if (apiUri == null || apiUri.host.isEmpty) return;
  // The answer decides which servers and key the device trusts.
  if (!_transportTrusted(apiUri)) {
    showToast(translate('account-server-not-https-tip'),
        timeout: const Duration(seconds: 8));
    return;
  }
  final resp = await http
      .get(Uri.parse('$api/api/client-config'), headers: getHttpHeaders())
      .timeout(const Duration(seconds: 10));
  // An account server without this keeps the settings made by hand.
  if (resp.statusCode != 200) return;
  final body = jsonDecode(utf8.decode(resp.bodyBytes));
  if (body is! Map) return;
  final key = (body['key'] ?? '').toString().trim();
  // Without the key the device could not register with that hbbs.
  if (key.isEmpty) return;
  var host = (body['host'] ?? '').toString().trim();
  if (host.isEmpty) {
    host = apiUri.host.contains(':') ? '[${apiUri.host}]' : apiUri.host;
  }
  final relay = (body['relay'] ?? '').toString().trim();

  final current = [
    await bind.mainGetOption(key: 'custom-rendezvous-server'),
    await bind.mainGetOption(key: 'relay-server'),
    await bind.mainGetOption(key: 'api-server'),
    await bind.mainGetOption(key: 'key'),
  ];
  if (!listEquals(current, [host, relay, api, key])) {
    await setServerConfig(
        null,
        null,
        ServerConfig(
            idServer: host, relayServer: relay, apiServer: api, key: key));
    showToast(translate('account-server-config-applied-tip'));
  }
  await _checkReachable(host, relay);
}

/// https, or plain http to this machine or the LAN.
bool _transportTrusted(Uri uri) {
  if (uri.scheme == 'https') return true;
  if (uri.scheme != 'http') return false;
  if (uri.host == 'localhost') return true;
  final ip = InternetAddress.tryParse(uri.host);
  if (ip == null) return false;
  if (ip.isLoopback || ip.isLinkLocal) return true;
  final b = ip.rawAddress;
  if (ip.type == InternetAddressType.IPv4) {
    return b[0] == 10 ||
        (b[0] == 172 && b[1] >= 16 && b[1] <= 31) ||
        (b[0] == 192 && b[1] == 168);
  }
  return (b[0] & 0xfe) == 0xfc;
}

/// A TCP connection to the ID server and to the relay, the two ports every
/// connection needs. Only the resolver is checked by the settings dialog.
Future<void> _checkReachable(String host, String relay) async {
  final socks = await bind.mainGetSocks();
  // Through a proxy, a direct connection says nothing.
  if (socks.isNotEmpty && socks[0].isNotEmpty) return;
  final id = _target(host, _kIdPort);
  if (id == null) return;
  // With no relay given, the relay is hbbr beside hbbs, one port up.
  final relayTarget = relay.isNotEmpty
      ? _target(relay, _kRelayPort)
      : (id.$1, id.$2 + 1);
  final failed = (await Future.wait([
    _unreachable(id),
    if (relayTarget != null) _unreachable(relayTarget),
  ]))
      .whereType<String>()
      .toList();
  if (failed.isNotEmpty) {
    showToast(
        translate('account-server-unreachable-tip')
            .replaceFirst('{}', failed.join(', ')),
        timeout: const Duration(seconds: 12));
  }
}

(String, int)? _target(String server, int defaultPort) {
  final uri = Uri.tryParse('tcp://$server');
  if (uri == null || uri.host.isEmpty) return null;
  return (uri.host, uri.hasPort ? uri.port : defaultPort);
}

Future<String?> _unreachable((String, int) target) async {
  try {
    final socket = await Socket.connect(target.$1, target.$2,
        timeout: const Duration(seconds: 5));
    socket.destroy();
    return null;
  } catch (_) {
    final host = target.$1.contains(':') ? '[${target.$1}]' : target.$1;
    return '$host:${target.$2}';
  }
}
