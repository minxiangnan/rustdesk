import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/login.dart';
import 'package:flutter_hbb/common/widgets/private_session.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/connection_page.dart';
import 'package:flutter_hbb/desktop/pages/desktop_home_page.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/peer_tab_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/utils/private_network.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

class _Binding extends Fake implements RustdeskImpl {
  String hidePasswordLogin = '';
  String? authenticatedProvider;
  Future<String?>? loginOptionsResponse;
  final localOptions = <String, String>{};
  String? logoutAuthorization;
  bool privateClient = false;
  String? deviceListAuthorization;
  int loginRequests = 0;
  static const account = 'alice@example.test';
  static const api = 'https://$privateServerHost:8443';

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name.replaceAll('{', '').replaceAll('}', '');

  @override
  String mainGetBuildinOption({required String key, dynamic hint}) =>
      switch (key) {
        kOptionHideAccountPasswordLogin => hidePasswordLogin,
        'private-server-domain' => privateClient ? privateServerHost : '',
        kOptionHideServerSetting => privateClient ? 'Y' : '',
        _ => '',
      };

  @override
  String mainGetLocalOption({required String key, dynamic hint}) =>
      key == kOptionEnableFlutterHttpOnRust ? 'Y' : localOptions[key] ?? '';

  @override
  Future<void> mainSetLocalOption({
    required String key,
    required String value,
    dynamic hint,
  }) async {
    localOptions[key] = value;
  }

  @override
  Future<String> mainGetMyId({dynamic hint}) async => '123456789';

  @override
  Future<String> mainGetUuid({dynamic hint}) async => 'test-device';

  @override
  String mainGetLoginDeviceInfo({dynamic hint}) =>
      '{"device_name":"Test Mac","os":"MacOS"}';

  @override
  Future<void> mainClearAb({dynamic hint}) async {}

  @override
  Future<void> mainClearGroup({dynamic hint}) async {}

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isOutgoingOnly({dynamic hint}) => true;

  @override
  Future<String> mainGetLastRemoteId({dynamic hint}) async => '123456789';

  @override
  Future<void> mainLoadRecentPeers({dynamic hint}) async {}

  @override
  Future<void> mainLoadLanPeers({dynamic hint}) async {}

  @override
  Future<void> queryOnlines({required List<String> ids, dynamic hint}) async {}

  @override
  Future<String> mainHandleRelayId({required String id, dynamic hint}) async =>
      id;

  @override
  bool isDisableAb({dynamic hint}) => privateClient;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<String> mainGetApiServer({dynamic hint}) async =>
      privateClient ? api : 'https://example.com';

  @override
  Future<String> mainGetOption({required String key, dynamic hint}) async =>
      switch (key) {
        'custom-rendezvous-server' => privateServerHost,
        'relay-server' => '$privateServerHost:21117',
        'api-server' => api,
        'key' => 'test-key',
        _ => '',
      };

  @override
  Future<void> mainSaveGroup({required String json, dynamic hint}) async {}

  @override
  Future<void> mainHttpRequest({
    required String url,
    required String method,
    String? body,
    required String header,
    dynamic hint,
  }) async {
    final path = Uri.parse(url).path;
    if (path == '/api/logout') {
      expectSync(method, 'post');
      logoutAuthorization = jsonDecode(header)['Authorization'] as String?;
    } else if (privateClient) {
      expectSync(Uri.parse(url).host, privateServerHost);
      if (path == '/api/login') {
        loginRequests++;
        expectSync(jsonDecode(body!)['id'], '123456789');
      }
      if (path == '/api/peers') {
        deviceListAuthorization =
            jsonDecode(header)['Authorization'] as String?;
      }
    } else {
      expectSync(path, '/api/login-options');
    }
  }

  @override
  Future<String?> mainGetHttpStatus({required String url, dynamic hint}) async {
    final path = Uri.parse(url).path;
    if (path == '/api/login-options' && !privateClient) {
      final pending = loginOptionsResponse;
      if (pending != null) return pending;
    }
    final body = switch (path) {
      '/api/logout' => {'ok': true},
      '/api/login-options' => privateClient ? [] : ['oidc/azure'],
      '/api/login' => {
        'type': 'access_token',
        'access_token': 'test-token',
        'user': {'name': account},
      },
      '/api/currentUser' => {'name': account},
      '/api/client-config' => {
        'host': privateServerHost,
        'relay': '$privateServerHost:21117',
        'key': 'test-key',
      },
      '/api/device-group/accessible' => {'data': [], 'total': 0},
      '/api/users' => {
        'data': [
          {'name': account},
        ],
        'total': 1,
      },
      '/api/peers' => {
        'data': [
          {
            'id': '234567890',
            'user_name': account,
            'info': {'device_name': 'Office Mac'},
          },
          {'id': '345678901', 'user_name': 'other@example.test'},
        ],
        'total': 2,
      },
      _ => throw StateError('Unexpected HTTP request: $path'),
    };
    return jsonEncode({
      'body': jsonEncode(body),
      'headers': {},
      'status_code': 200,
    });
  }

  @override
  Future<void> mainAccountAuth(
      {required String op, required bool rememberMe, dynamic hint}) async {
    authenticatedProvider = op;
  }

  @override
  Future<void> mainAccountAuthCancel({dynamic hint}) async {}

  @override
  Future<String> mainAccountAuthResult({dynamic hint}) async => '';

  @override
  String mainGetAppNameSync({dynamic hint}) => 'RustDesk';
}

void main() {
  final binding = _Binding();

  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  Future<void> openLogin(WidgetTester tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    loginDialog();
    addTearDown(gFFI.dialogManager.dismissAll);
    await tester.pumpAndSettle();
  }

  Future<void> openPrivateConnectionPage(WidgetTester tester) async {
    binding.privateClient = true;
    Get.put(false.obs, tag: 'stop-service');
    addTearDown(() {
      binding.privateClient = false;
      Get.delete<RxBool>(tag: 'stop-service');
    });
    await tester.pumpWidget(const MaterialApp(
      home: Scaffold(body: ConnectionPage()),
    ));
    await tester.pumpAndSettle();
  }

  testWidgets('private Connect by ID reveals the ID field and Connect button',
      (tester) async {
    await openPrivateConnectionPage(tester);
    await tester.tap(find.text('Connect by ID'));
    await tester.pumpAndSettle();

    expect(tester.takeException(), isNull);
    final field = find.widgetWithText(TextField, 'Enter Remote ID');
    expect(field.hitTestable(), findsOneWidget);
    expect(tester.widget<TextField>(field).controller?.text, '123 456 789');
    expect(find.widgetWithText(ElevatedButton, 'Connect').hitTestable(),
        findsOneWidget);

    await tester.enterText(field, '987654321');
    await tester.pumpAndSettle();
    final idInput = find.byType(TextField);
    expect(tester.widget<TextField>(idInput).controller?.text, '987 654 321');

    await tester.tap(find.text('Connect by ID'));
    await tester.pumpAndSettle();
    expect(idInput, findsNothing);

    await tester.tap(find.text('Connect by ID'));
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    expect(idInput.hitTestable(), findsOneWidget);
    expect(tester.widget<TextField>(idInput).controller?.text, '987 654 321');
    expect(find.widgetWithText(ElevatedButton, 'Connect').hitTestable(),
        findsOneWidget);

    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets('clicking an online private device starts remote desktop',
      (tester) async {
    const channel = MethodChannel('mixin.one/flutter_multi_window_channel');
    final messenger = tester.binding.defaultBinaryMessenger;
    final connections = <String>[];
    messenger.setMockMethodCallHandler(channel, (call) async {
      expect(call.method, kWindowConnect);
      final arguments = call.arguments['arguments'] as Map;
      connections.add(arguments['id'] as String);
    });
    addTearDown(() => messenger.setMockMethodCallHandler(channel, null));

    const peerId = '234567890';
    final group = gFFI.groupModel;
    group.peers.add(Peer.fromJson({'id': peerId, 'hostname': 'Office Mac'}));
    addTearDown(group.peers.clear);
    await platformFFI.tryHandle({'name': group.peersModel.loadEvent});
    await openPrivateConnectionPage(tester);
    final peerName = find.text('Office Mac');
    expect(find.text('Status unknown'), findsOneWidget);

    await tester.tap(peerName);
    await tester.pumpAndSettle();
    expect(connections, isEmpty);

    await platformFFI.tryHandle({
      'name': Peers.queryOnlinesEvent,
      'onlines': peerId,
      'offlines': '',
    });
    await tester.pumpAndSettle();
    expect(find.text('Online'), findsOneWidget);

    await tester.tap(peerName);
    await tester.pumpAndSettle();
    expect(connections, [peerId]);
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets('desktop account panel signs out and exposes login again',
      (tester) async {
    final user = gFFI.userModel;
    binding.localOptions['access_token'] = 'test-token';
    user.userName.value = _Binding.account;
    user.sessionVerified.value = true;
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(body: DesktopAccountPanel()),
    ));

    expect(find.text(_Binding.account), findsOneWidget);
    await tester.tap(find.text('Logout'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('OK'));
    await tester.pumpAndSettle();

    expect(binding.logoutAuthorization, 'Bearer test-token');
    expect(binding.localOptions['access_token'], '');
    expect(user.sessionVerified.value, isFalse);
    expect(find.text(_Binding.account), findsNothing);
    expect(find.text('Login'), findsOneWidget);

    await tester.tap(find.text('Login'));
    await tester.pumpAndSettle();
    expect(find.widgetWithText(TextField, 'Password'), findsOneWidget);
    gFFI.dialogManager.dismissAll();
    await tester.pumpAndSettle();
  });

  testWidgets('private sign-in requires confirmation before syncing devices', (
    tester,
  ) async {
    binding.privateClient = true;
    addTearDown(() async {
      binding.privateClient = false;
      await gFFI.userModel.reset(resetOther: true);
    });
    final tabs = gFFI.peerTabModel;
    tabs.setCurrentTab(PeerTabIndex.recent.index);
    tabs.setTabVisible(PeerTabIndex.group.index, false);
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const PrivateSignInPage(),
    ));
    await tester.pumpAndSettle();
    expect(find.text(_Binding.api), findsOneWidget);
    expect(tester.widget<TextField>(
        find.widgetWithText(TextField, 'Server')).readOnly, isTrue);

    await tester.enterText(
      find.widgetWithText(TextField, 'Username'),
      _Binding.account,
    );
    final password = find.widgetWithText(TextField, 'Password');
    await tester.enterText(password, 'test-password');
    final submit = find.byKey(const ValueKey('private-sign-in-submit'));
    final previousRequests = binding.loginRequests;
    await tester.tap(submit);
    await tester.pumpAndSettle();
    final dialog = find.byType(AlertDialog);
    expect(
      find.descendant(of: dialog, matching: find.text(_Binding.api)),
      findsOneWidget,
    );
    expect(
      find.descendant(of: dialog, matching: find.text(_Binding.account)),
      findsOneWidget,
    );
    expect(
      find.descendant(of: dialog, matching: find.text('test-password')),
      findsNothing,
    );
    expect(binding.loginRequests, previousRequests);

    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(dialog, findsNothing);
    expect(
      tester.widget<TextField>(password).controller?.text,
      'test-password',
    );
    expect(binding.loginRequests, previousRequests);

    await tester.tap(submit);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Confirm sign-in'));
    await tester.pumpAndSettle();

    expect(binding.loginRequests, previousRequests + 1);
    expect(gFFI.userModel.sessionVerified.value, isTrue);
    expect(tabs.currentTab, PeerTabIndex.group.index);
    expect(tabs.visibleEnabledOrderedIndexs, contains(PeerTabIndex.group.index));
    expect(binding.deviceListAuthorization, 'Bearer test-token');
    expect(gFFI.groupModel.peers.map((peer) => peer.hostname), ['Office Mac']);
  });

  for (final option in ['', 'N', 'Y']) {
    testWidgets('account password visibility with option "$option"',
        (tester) async {
      binding.hidePasswordLogin = option;
      binding.authenticatedProvider = null;
      await openLogin(tester);
      final hidden = option == 'Y';
      // Server address, username and password.
      expect(find.byType(TextField), hidden ? findsNothing : findsNWidgets(3));
      expect(find.widgetWithText(TextField, 'Server'),
          hidden ? findsNothing : findsOneWidget);
      expect(find.widgetWithText(ElevatedButton, 'Login'),
          hidden ? findsNothing : findsOneWidget);
      expect(find.text('or'), hidden ? findsNothing : findsOneWidget);
      expect(find.text('Continue with Microsoft'), findsOneWidget);
      final dialog =
          tester.widget<CustomAlertDialog>(find.byType(CustomAlertDialog));
      expect(dialog.onSubmit, hidden ? isNull : isNotNull);
      await tester.tap(find.text('Continue with Microsoft'));
      await tester.pump();
      expect(binding.authenticatedProvider, 'azure');
      gFFI.dialogManager.dismissAll();
      await tester.pumpAndSettle();
    });
  }

  testWidgets('OIDC-only login shows loading before an empty provider response',
      (tester) async {
    binding.hidePasswordLogin = 'Y';
    final response = Completer<String?>();
    binding.loginOptionsResponse = response.future;
    addTearDown(() async {
      binding.loginOptionsResponse = null;
      gFFI.dialogManager.dismissAll();
      await tester.pumpAndSettle();
    });
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    loginDialog();
    final unavailable = find.text('username-login-disabled-oidc-unavailable');

    // Render the first frame before the zero-delay fetch timer runs.
    await tester.pump();
    expect(find.byType(LinearProgressIndicator), findsOneWidget);
    expect(unavailable, findsNothing);

    await tester.pump(const Duration(milliseconds: 100));
    expect(find.byType(LinearProgressIndicator), findsOneWidget);
    expect(unavailable, findsNothing);

    response.complete(
        jsonEncode({'body': '[]', 'headers': {}, 'status_code': 200}));
    await tester.pumpAndSettle();
    expect(find.byType(LinearProgressIndicator), findsNothing);
    expect(unavailable, findsOneWidget);
    expect(find.text('Retry'), findsNothing);
  });

  testWidgets('a saved session opens on the start screen, not the form',
      (tester) async {
    binding.privateClient = true;
    binding.localOptions['access_token'] = 'test-token';
    final user = gFFI.userModel;
    user.userName.value = _Binding.account;
    user.sessionVerified.value = false;
    addTearDown(() async {
      binding.localOptions.remove('access_token');
      binding.privateClient = false;
      await user.reset(resetOther: true);
    });
    await tester.pumpWidget(const MaterialApp(
      home: PrivateSessionGate(home: Text('devices home')),
    ));
    await tester.pump();

    expect(find.byType(PrivateStartScreen), findsOneWidget);
    expect(find.text(_Binding.account), findsOneWidget);
    expect(find.text('private-restoring-session'), findsOneWidget);
    expect(find.byType(PrivateSignInPage), findsNothing);

    // The server confirms the session. The screen does not give way in the
    // same frame: it holds for its least time, so that it does not flash.
    user.sessionVerified.value = true;
    await tester.pump();
    expect(find.byType(PrivateStartScreen), findsOneWidget);

    await tester.pump(const Duration(milliseconds: 1000));
    await tester.pumpAndSettle();
    expect(find.text('devices home'), findsOneWidget);
    expect(find.byType(PrivateStartScreen), findsNothing);
    expect(tester.takeException(), isNull);
  });

  testWidgets('the form opens at once without a saved session', (tester) async {
    binding.privateClient = true;
    final user = gFFI.userModel;
    user.sessionVerified.value = false;
    addTearDown(() async {
      binding.privateClient = false;
      await user.reset(resetOther: true);
    });
    await tester.pumpWidget(const MaterialApp(
      home: PrivateSessionGate(home: Text('devices home')),
    ));
    await tester.pump();

    expect(find.byType(PrivateSignInPage), findsOneWidget);
    expect(find.byType(PrivateStartScreen), findsNothing);

    // A sign-in that the server accepted opens the devices.
    user.sessionVerified.value = true;
    await tester.pump(const Duration(milliseconds: 1000));
    await tester.pumpAndSettle();
    expect(find.text('devices home'), findsOneWidget);
    expect(find.byType(PrivateSignInPage), findsNothing);
    expect(tester.takeException(), isNull);
  });
}
