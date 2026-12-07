import 'package:flutter/foundation.dart';
import 'package:url_launcher/url_launcher.dart' as launcher;

import '../models/platform_model.dart';

export 'package:url_launcher/url_launcher.dart' show LaunchMode;

const privateServerHost = 'rustdesk.cn60.monite.cn';

bool get privateNetworkEnabled =>
    !kIsWeb &&
    bind.mainGetBuildinOption(key: 'private-server-domain') == privateServerHost;

bool isPrivateApiUrl(Uri url) =>
    url.scheme == 'https' &&
    url.host == privateServerHost &&
    url.port == 8443 &&
    url.userInfo.isEmpty;

bool _canOpen(Uri url) =>
    (url.scheme == 'file' && url.host.isEmpty) || isPrivateApiUrl(url);

Future<bool> launchUrl(
  Uri url, {
  launcher.LaunchMode mode = launcher.LaunchMode.platformDefault,
}) async {
  if (privateNetworkEnabled && !_canOpen(url)) return false;
  return launcher.launchUrl(url, mode: mode);
}

Future<bool> launchUrlString(String url) async {
  final uri = Uri.tryParse(url);
  return uri != null && await launchUrl(uri);
}

Future<bool> openScreenRecordingSettings() => launcher.launchUrl(Uri.parse(
    'x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture'));
