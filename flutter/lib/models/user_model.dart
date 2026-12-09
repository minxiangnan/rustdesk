import 'dart:async';
import 'dart:convert';

import 'package:bot_toast/bot_toast.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/models/ab_model.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../utils/http_service.dart' as http;
import '../utils/private_network.dart';
import 'account_server_config.dart';
import 'model.dart';
import 'platform_model.dart';

String? refreshingToken;

/// How often a saved session is confirmed again on its own before the start
/// screen asks the user to retry.
const _restoreAttempts = 3;

/// How long the address book and the devices may take behind the start screen.
const _startSyncTimeout = Duration(seconds: 3);

class UserModel {
  final RxBool sessionVerified = false.obs;
  /// A saved session is being confirmed with the server: at start-up, and
  /// again each time that is retried.
  final RxBool sessionRestoring = false.obs;
  /// The server did not confirm the saved session and did not reject it
  /// either, so the session is kept and the start screen offers a retry.
  final RxBool sessionRestoreFailed = false.obs;
  /// Shown on the sign-in form when the user lands there without asking for
  /// it, such as after the server rejected a saved session.
  final RxString signInNotice = ''.obs;
  /// The account of the session the server rejected, kept so the sign-in
  /// form opens with it filled in.
  String lastRejectedAccount = '';
  final RxString userName = ''.obs;
  final RxString displayName = ''.obs;
  final RxString avatar = ''.obs;
  final RxBool isAdmin = false.obs;
  final RxString networkError = ''.obs;
  // True when networkError carries a server-reported error rather than a
  // connectivity failure; netWorkErrorWidget hides the network tip then.
  final RxBool networkErrorFromServer = false.obs;
  bool get isLogin => userName.isNotEmpty;
  String get displayNameOrUserName =>
      displayName.value.trim().isEmpty ? userName.value : displayName.value;
  String get accountLabelWithHandle {
    final username = userName.value.trim();
    if (username.isEmpty) {
      return '';
    }
    final preferred = displayName.value.trim();
    if (preferred.isEmpty || preferred == username) {
      return username;
    }
    return '$preferred (@$username)';
  }

  WeakReference<FFI> parent;
  Timer? _restoreRetry;
  int _restoreFailures = 0;

  UserModel(this.parent) {
    userName.listen((p0) {
      // When user name becomes empty, show login button
      // When user name becomes non-empty:
      //  For _updateLocalUserInfo, network error will be set later
      //  For login success, should clear network error
      networkError.value = '';
    });
  }

  Future<void> refreshCurrentUser() async {
    if (bind.isDisableAccount()) {
      sessionRestoring.value = false;
      return;
    }
    networkError.value = '';
    networkErrorFromServer.value = false;
    final token = bind.mainGetLocalOption(key: 'access_token');
    if (token == '') {
      await updateOtherModels();
      return;
    }
    final restoring = privateNetworkEnabled && !sessionVerified.value;
    if (restoring) {
      _restoreRetry?.cancel();
      sessionRestoring.value = true;
      sessionRestoreFailed.value = false;
    }
    var claimed = false;
    var failed = false;
    var devicesSynced = false;
    try {
      _updateLocalUserInfo();
      final url = await bind.mainGetApiServer();
      final body = {
        'id': await bind.mainGetMyId(),
        'uuid': await bind.mainGetUuid()
      };
      if (refreshingToken == token) return;
      refreshingToken = token;
      claimed = true;
      final http.Response response;
      try {
        response = await http.post(Uri.parse('$url/api/currentUser'),
            headers: {
              'Content-Type': 'application/json',
              'Authorization': 'Bearer $token'
            },
            body: json.encode(body));
      } catch (e) {
        networkError.value = e.toString();
        rethrow;
      }
      if (bind.mainGetLocalOption(key: 'access_token') != token) return;
      final status = response.statusCode;
      if (status == 401 || status == 400) {
        if (restoring) {
          lastRejectedAccount = userName.value.trim();
          signInNotice.value = 'private-session-expired';
        }
        await reset(resetOther: status == 401);
        return;
      }
      final data = json.decode(decode_http_response(response));
      final error = data['error'];
      if (error != null) {
        // The only failure known to come from the server itself, so the
        // check-your-network tip does not apply. Flag before the message is
        // set in the catch below so rebuilds read a consistent pair.
        networkErrorFromServer.value = true;
        throw error;
      }

      if (status != 200 || !await applyAccountServerConfig(token)) {
        throw translate('Invalid server configuration');
      }
      if (bind.mainGetLocalOption(key: 'access_token') != token) return;
      final user = UserPayload.fromJson(data);
      _parseAndUpdateUser(user);
      final signedIn = user.name.isNotEmpty;
      if (signedIn && privateNetworkEnabled && !sessionVerified.value) {
        gFFI.peerTabModel.showAccountDevices();
        // The devices are what opens next. They load here, behind the start
        // screen, so that page opens with them in place.
        await _syncForStart();
        devicesSynced = true;
      }
      if (signedIn) signInNotice.value = '';
      sessionVerified.value = signedIn;
    } catch (e) {
      debugPrint('Failed to refreshCurrentUser: $e');
      // Surface failures in the address book / group tabs, which offer a
      // retry. Anything not flagged above -- transport errors, non-JSON or
      // unexpected-schema bodies (e.g. a filter's block page) -- keeps the
      // check-your-network tip.
      failed = true;
      if (networkError.value.isEmpty) {
        networkError.value = e.toString();
      }
    } finally {
      if (claimed && refreshingToken == token) refreshingToken = null;
      if (sessionVerified.value && !devicesSynced) await updateOtherModels();
      if (restoring && claimed) _settleRestore(failed);
    }
  }

  Future<void> _syncForStart() async {
    try {
      await updateOtherModels().timeout(_startSyncTimeout);
    } catch (e) {
      // A slow address book must not hold the start screen. The devices keep
      // loading behind the page that opens.
      debugPrint('Loading the address book and devices failed: $e');
    }
  }

  /// Ends a confirmation of the saved session. A server that rejected it has
  /// already signed out. One that could not be reached is tried again a few
  /// times, which covers a device that started before its network was up,
  /// and the start screen keeps its spinner meanwhile.
  void _settleRestore(bool failed) {
    final signedOut =
        bind.mainGetLocalOption(key: 'access_token').isEmpty;
    if (!failed || sessionVerified.value || signedOut) {
      _restoreFailures = 0;
      sessionRestoring.value = false;
      sessionRestoreFailed.value = false;
      return;
    }
    if (_restoreFailures < _restoreAttempts) {
      _restoreFailures += 1;
      _restoreRetry?.cancel();
      _restoreRetry = Timer(
        Duration(seconds: 2 * _restoreFailures),
        () => unawaited(refreshCurrentUser()),
      );
      return;
    }
    _restoreFailures = 0;
    sessionRestoring.value = false;
    sessionRestoreFailed.value = true;
  }

  /// Confirms the saved session again, from the start screen's retry.
  void retryRestore() {
    unawaited(refreshCurrentUser());
  }

  /// Signs out from the start screen, which the server could not confirm the
  /// saved session against, and returns to the sign-in form.
  Future<void> abandonRestore() async {
    _restoreRetry?.cancel();
    sessionRestoring.value = false;
    sessionRestoreFailed.value = false;
    await reset(resetOther: true);
  }

  static Map<String, dynamic>? getLocalUserInfo() {
    final userInfo = bind.mainGetLocalOption(key: 'user_info');
    if (userInfo == '') {
      return null;
    }
    try {
      return json.decode(userInfo);
    } catch (e) {
      debugPrint('Failed to get local user info "$userInfo": $e');
    }
    return null;
  }

  _updateLocalUserInfo() {
    final userInfo = getLocalUserInfo();
    if (userInfo != null) {
      userName.value = (userInfo['name'] ?? '').toString();
      displayName.value = (userInfo['display_name'] ?? '').toString();
      avatar.value = (userInfo['avatar'] ?? '').toString();
    }
  }

  Future<void> reset({bool resetOther = false}) async {
    _restoreRetry?.cancel();
    _restoreFailures = 0;
    sessionVerified.value = false;
    await bind.mainSetLocalOption(key: 'access_token', value: '');
    await bind.mainSetLocalOption(key: 'user_info', value: '');
    if (resetOther) {
      await gFFI.abModel.reset();
      await gFFI.groupModel.reset();
    }
    userName.value = '';
    displayName.value = '';
    avatar.value = '';
  }

  _parseAndUpdateUser(UserPayload user) {
    userName.value = user.name;
    displayName.value = user.displayName;
    avatar.value = user.avatar;
    isAdmin.value = user.isAdmin;
    bind.mainSetLocalOption(key: 'user_info', value: jsonEncode(user));
    if (isWeb) {
      // ugly here, tmp solution
      bind.mainSetLocalOption(key: 'verifier', value: user.verifier ?? '');
    }
  }

  // update ab and group status
  static Future<void> updateOtherModels() async {
    await Future.wait([
      gFFI.abModel.pullAb(force: ForcePullAb.listAndCurrent, quiet: false),
      gFFI.groupModel.pull()
    ]);
  }

  Future<void> logOut({String? apiServer}) async {
    final tag = gFFI.dialogManager.showLoading(translate('Waiting'));
    try {
      final url = apiServer ?? await bind.mainGetApiServer();
      final authHeaders = getHttpHeaders();
      authHeaders['Content-Type'] = "application/json";
      await http
          .post(Uri.parse('$url/api/logout'),
              body: jsonEncode({
                'id': await bind.mainGetMyId(),
                'uuid': await bind.mainGetUuid(),
              }),
              headers: authHeaders)
          .timeout(Duration(seconds: 2));
    } catch (e) {
      debugPrint("request /api/logout failed: err=$e");
    } finally {
      await reset(resetOther: true);
      gFFI.dialogManager.dismissByTag(tag);
    }
  }

  /// throw [RequestException]
  /// [apiServer] is an address typed at sign-in, before it is saved.
  Future<LoginResponse> login(LoginRequest loginRequest,
      {String? apiServer}) async {
    final url = apiServer ?? await bind.mainGetApiServer();
    final resp = await http.post(Uri.parse('$url/api/login'),
        headers: {'Content-Type': 'application/json'},
        body: jsonEncode(loginRequest.toJson()));

    final Map<String, dynamic> body;
    try {
      body = jsonDecode(decode_http_response(resp));
    } catch (e) {
      debugPrint("login: jsonDecode resp body failed: ${e.toString()}");
      if (resp.statusCode != 200) {
        BotToast.showText(
            contentColor: Colors.red, text: 'HTTP ${resp.statusCode}');
      }
      rethrow;
    }
    if (resp.statusCode != 200) {
      throw RequestException(resp.statusCode, body['error'] ?? '');
    }
    if (body['error'] != null) {
      throw RequestException(0, body['error']);
    }

    return getLoginResponseFromAuthBody(body);
  }

  LoginResponse getLoginResponseFromAuthBody(Map<String, dynamic> body) {
    final LoginResponse loginResponse;
    try {
      loginResponse = LoginResponse.fromJson(body);
    } catch (e) {
      debugPrint("login: jsonDecode LoginResponse failed: ${e.toString()}");
      rethrow;
    }

    final isLogInDone = loginResponse.type == HttpType.kAuthResTypeToken &&
        loginResponse.access_token != null;
    if (isLogInDone && loginResponse.user != null) {
      _parseAndUpdateUser(loginResponse.user!);
    }

    return loginResponse;
  }

  /// Throws on network failures, non-success responses, and invalid response
  /// data. Returns an empty list when no API server is configured or a
  /// successful response contains no third-party login options.
  static Future<List<dynamic>> queryOidcLoginOptions() async {
    if (privateNetworkEnabled) return [];
    final url = await bind.mainGetApiServer();
    if (url.trim().isEmpty) return [];
    final resp = await http.get(Uri.parse('$url/api/login-options'));
    const successStatusCodeStart = 200;
    const successStatusCodeEnd = 300;
    if (resp.statusCode < successStatusCodeStart ||
        resp.statusCode >= successStatusCodeEnd) {
      throw RequestException(
          resp.statusCode, resp.reasonPhrase ?? 'Request failed');
    }
    final List<String> ops = [];
    for (final item in jsonDecode(resp.body)) {
      ops.add(item as String);
    }
    for (final item in ops) {
      if (item.startsWith('common-oidc/')) {
        return jsonDecode(item.substring('common-oidc/'.length));
      }
    }
    return ops
        .where((item) => item.startsWith('oidc/'))
        .map((item) => {'name': item.substring('oidc/'.length)})
        .toList();
  }
}
