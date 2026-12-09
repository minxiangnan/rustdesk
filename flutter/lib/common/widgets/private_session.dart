import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:get/get.dart';

import '../../common.dart';
import 'login.dart';
import 'private_button.dart';

/// How long the start screen stays, also when the server answers at once.
/// A screen that shows for a frame or two reads as a flicker.
const _kLeastStartScreen = Duration(milliseconds: 800);

const _kPageFade = Duration(milliseconds: 320);

enum _StartStage { start, signIn, home }

/// Opens on the devices of a device that is signed in, and on the sign-in
/// form when it is not.
///
/// A saved session is confirmed with the server first, and the start screen
/// covers that. It stays up until the devices are in place, so the form is
/// not shown to a user who is signed in, and the devices do not pop in.
class PrivateSessionGate extends StatefulWidget {
  const PrivateSessionGate({super.key, required this.home});

  final Widget home;

  @override
  State<PrivateSessionGate> createState() => _PrivateSessionGateState();
}

class _PrivateSessionGateState extends State<PrivateSessionGate> {
  final _user = gFFI.userModel;
  late final Worker _worker;
  late _StartStage _stage;
  DateTime _stageSince = DateTime.now();
  Timer? _switchTimer;

  @override
  void initState() {
    super.initState();
    // `runMainApp` has already asked the server about the saved session when
    // this is built, so a saved session starts on the start screen.
    final saved = bind.mainGetLocalOption(key: 'access_token').isNotEmpty &&
        !bind.isDisableAccount();
    _stage = _user.sessionVerified.value
        ? _StartStage.home
        : saved
            ? _StartStage.start
            : _StartStage.signIn;
    _worker = everAll(
      [
        _user.sessionVerified,
        _user.sessionRestoring,
        _user.sessionRestoreFailed,
      ],
      (_) => _follow(),
    );
  }

  @override
  void dispose() {
    _worker.dispose();
    _switchTimer?.cancel();
    super.dispose();
  }

  _StartStage _target() {
    if (_user.sessionVerified.value) return _StartStage.home;
    if (_user.sessionRestoring.value || _user.sessionRestoreFailed.value) {
      return _StartStage.start;
    }
    return _StartStage.signIn;
  }

  /// Moves to the page the session is in. The timer keeps a change of state
  /// out of a build, and holds the start screen for its least time.
  void _follow() {
    _switchTimer?.cancel();
    final shown = DateTime.now().difference(_stageSince);
    final wait = _stage == _StartStage.start && shown < _kLeastStartScreen
        ? _kLeastStartScreen - shown
        : Duration.zero;
    _switchTimer = Timer(wait, () {
      if (!mounted) return;
      final target = _target();
      if (target == _stage) return;
      setState(() {
        _stage = target;
        _stageSince = DateTime.now();
      });
    });
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedSwitcher(
      duration: _kPageFade,
      switchInCurve: Curves.easeOutCubic,
      switchOutCurve: Curves.easeInCubic,
      transitionBuilder: (child, animation) => FadeTransition(
        opacity: animation,
        child: ScaleTransition(
          scale: Tween<double>(begin: 0.985, end: 1).animate(animation),
          child: child,
        ),
      ),
      child: switch (_stage) {
        _StartStage.start => const PrivateStartScreen(
            key: ValueKey('private-start'),
          ),
        _StartStage.signIn => const PrivateSignInPage(
            key: ValueKey('private-sign-in'),
          ),
        _StartStage.home => KeyedSubtree(
            key: const ValueKey('private-home'),
            child: widget.home,
          ),
      },
    );
  }
}

/// The screen shown while the server confirms a saved session, and when it
/// could not be reached to.
class PrivateStartScreen extends StatelessWidget {
  const PrivateStartScreen({super.key});

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      body: Center(
        child: Padding(
          padding: const EdgeInsets.all(32),
          child: Obx(() {
            final user = gFFI.userModel;
            return _StartPanel(
              failed: user.sessionRestoreFailed.value,
              account: user.displayNameOrUserName,
              syncing: gFFI.groupModel.groupLoading.value,
            );
          }),
        ),
      ),
    );
  }
}

class _StartPanel extends StatefulWidget {
  const _StartPanel({
    required this.failed,
    required this.account,
    required this.syncing,
  });

  final bool failed;
  final String account;
  final bool syncing;

  @override
  State<_StartPanel> createState() => _StartPanelState();
}

class _StartPanelState extends State<_StartPanel>
    with SingleTickerProviderStateMixin {
  late final AnimationController _entrance = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 480),
  )..forward();

  @override
  void dispose() {
    _entrance.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return FadeTransition(
      opacity: CurvedAnimation(parent: _entrance, curve: Curves.easeOutCubic),
      child: AnimatedBuilder(
        animation: _entrance,
        builder: (context, child) => Transform.translate(
          // Rises a little while it fades in.
          offset: Offset(
            0,
            12 * (1 - Curves.easeOutCubic.transform(_entrance.value)),
          ),
          child: child,
        ),
        child: AnimatedSwitcher(
          duration: _kPageFade,
          switchInCurve: Curves.easeOutCubic,
          switchOutCurve: Curves.easeInCubic,
          child: widget.failed ? _unreachable() : _restoring(),
        ),
      ),
    );
  }

  Widget _restoring() {
    final theme = Theme.of(context);
    final accent = privateAccent(context);
    return Column(
      key: const ValueKey('restoring'),
      mainAxisSize: MainAxisSize.min,
      children: [
        Container(
          width: 92,
          height: 92,
          decoration: BoxDecoration(
            shape: BoxShape.circle,
            color: accent.withOpacity(0.06),
            boxShadow: [
              BoxShadow(
                color: accent.withOpacity(0.12),
                blurRadius: 24,
                offset: const Offset(0, 8),
              ),
            ],
          ),
          child: Stack(
            alignment: Alignment.center,
            children: [
              Padding(
                padding: const EdgeInsets.all(3),
                child: CircularProgressIndicator(
                  strokeWidth: 2.4,
                  valueColor: AlwaysStoppedAnimation<Color>(accent),
                  backgroundColor: accent.withOpacity(0.10),
                ),
              ),
              loadIcon(44),
            ],
          ),
        ),
        const SizedBox(height: 22),
        Text(
          bind.mainGetAppNameSync(),
          style: theme.textTheme.titleLarge?.copyWith(
            fontWeight: FontWeight.w600,
          ),
        ),
        if (widget.account.isNotEmpty)
          Padding(
            padding: const EdgeInsets.only(top: 4),
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 320),
              child: Text(
                widget.account,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
            ),
          ),
        const SizedBox(height: 26),
        AnimatedSwitcher(
          duration: _kPageFade,
          child: Text(
            translate(
              widget.syncing
                  ? 'private-syncing-devices'
                  : 'private-restoring-session',
            ),
            key: ValueKey(widget.syncing),
            style: theme.textTheme.bodySmall?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ),
      ],
    );
  }

  Widget _unreachable() {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final radius = BorderRadius.circular(10);
    return Column(
      key: const ValueKey('unreachable'),
      mainAxisSize: MainAxisSize.min,
      children: [
        Container(
          width: 76,
          height: 76,
          decoration: BoxDecoration(
            shape: BoxShape.circle,
            color: colors.error.withOpacity(0.10),
          ),
          child: Icon(Icons.cloud_off_rounded, size: 36, color: colors.error),
        ),
        const SizedBox(height: 18),
        Text(
          translate('private-restore-unreachable'),
          style: theme.textTheme.titleMedium?.copyWith(
            fontWeight: FontWeight.w600,
          ),
        ),
        const SizedBox(height: 6),
        ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 300),
          child: Text(
            translate('private-restore-kept'),
            textAlign: TextAlign.center,
            style: theme.textTheme.bodyMedium?.copyWith(
              color: colors.onSurfaceVariant,
            ),
          ),
        ),
        const SizedBox(height: 24),
        Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            SizedBox(
              height: 40,
              child: FilledButton.icon(
                key: const ValueKey('private-restore-retry'),
                style: FilledButton.styleFrom(
                  backgroundColor: privateAccent(context),
                  foregroundColor: privateOnAccent(context),
                  minimumSize: const Size(0, 40),
                  padding: const EdgeInsets.symmetric(horizontal: 18),
                  tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                  shape: RoundedRectangleBorder(borderRadius: radius),
                  elevation: 0,
                ),
                onPressed: () => gFFI.userModel.retryRestore(),
                icon: const Icon(Icons.refresh_rounded, size: 18),
                label: Text(translate('private-retry')),
              ),
            ),
            const SizedBox(width: 8),
            SizedBox(
              height: 40,
              child: TextButton(
                key: const ValueKey('private-restore-sign-out'),
                style: TextButton.styleFrom(
                  foregroundColor: colors.onSurfaceVariant,
                  minimumSize: const Size(0, 40),
                  padding: const EdgeInsets.symmetric(horizontal: 16),
                  tapTargetSize: MaterialTapTargetSize.shrinkWrap,
                  shape: RoundedRectangleBorder(borderRadius: radius),
                ),
                onPressed: () => gFFI.userModel.abandonRestore(),
                child: Text(translate('private-sign-out')),
              ),
            ),
          ],
        ),
      ],
    );
  }
}
