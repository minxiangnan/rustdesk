import 'dart:math' as math;

import 'package:flutter/material.dart';

/// The accent of the private pages: the colour of an online device.
const kPrivateAccent = Color(0xFF145BCA);
const kPrivateAccentDark = Color(0xFF91BFFF);

Color privateAccent(BuildContext context) =>
    Theme.of(context).brightness == Brightness.dark
        ? kPrivateAccentDark
        : kPrivateAccent;

/// Text drawn on a filled accent button.
Color privateOnAccent(BuildContext context) =>
    Theme.of(context).brightness == Brightness.dark
        ? const Color(0xFF0A1A33)
        : Colors.white;

const _kHeight = 36.0;
const _kFade = Duration(milliseconds: 140);
const _kTurn = Duration(milliseconds: 700);

/// A button of the private pages.
///
/// A filled button rests on a tint of the accent and takes the accent itself
/// under the pointer. The others keep a hairline and take a tint. The fill,
/// the label and the icon change together over one short fade.
///
/// A busy button keeps its look and turns its leading icon instead, so that a
/// short action reads as one smooth turn and a long one as a spin.
class PrivateActionButton extends StatefulWidget {
  const PrivateActionButton({
    super.key,
    required this.label,
    this.onPressed,
    this.filled = false,
    this.leading,
    this.trailing,
    this.busy = false,
  });

  final String label;
  final VoidCallback? onPressed;
  final bool filled;
  final IconData? leading;
  final IconData? trailing;

  /// Shows a spinner in place of the leading icon, for an action that is
  /// still running. The button keeps its size meanwhile.
  final bool busy;

  @override
  State<PrivateActionButton> createState() => _PrivateActionButtonState();
}

class _PrivateActionButtonState extends State<PrivateActionButton>
    with SingleTickerProviderStateMixin {
  bool _hovered = false;
  bool _focused = false;
  bool _spinning = false;
  late final AnimationController _turn;

  @override
  void initState() {
    super.initState();
    _turn = AnimationController(vsync: this, duration: _kTurn);
    // A button can be built while its action already runs.
    _followBusy();
  }

  @override
  void didUpdateWidget(PrivateActionButton oldWidget) {
    super.didUpdateWidget(oldWidget);
    _followBusy();
  }

  /// Spins the leading icon for as long as the action runs. When it ends, the
  /// icon runs to the end of its turn, so it lands where it started.
  void _followBusy() {
    final busy = widget.busy && widget.onPressed != null;
    if (busy == _spinning) return;
    _spinning = busy;
    if (busy) {
      _turn.repeat();
    } else {
      _turn.forward(from: _turn.value);
    }
  }

  @override
  void dispose() {
    _turn.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final colors = theme.colorScheme;
    final accent = privateAccent(context);
    final enabled = widget.onPressed != null;
    final busy = enabled && widget.busy;
    final hovered = enabled && !busy && _hovered;
    final radius = BorderRadius.circular(10);

    final Color fill;
    final Color ink;
    final Border border;
    if (!enabled) {
      fill = colors.onSurface.withOpacity(0.08);
      ink = colors.onSurface.withOpacity(0.38);
      border = Border.all(color: theme.dividerColor);
    } else if (widget.filled) {
      fill = hovered ? accent : accent.withOpacity(0.10);
      ink = hovered ? privateOnAccent(context) : accent;
      border = _focused
          ? Border.all(color: accent, width: 1.5)
          : Border.all(color: Colors.transparent);
    } else {
      fill = hovered ? accent.withOpacity(0.08) : colors.surface;
      ink = hovered ? accent : colors.onSurface;
      border = Border.all(
        color: _focused
            ? accent
            : hovered
                ? accent.withOpacity(0.45)
                : theme.dividerColor,
        width: _focused ? 1.5 : 1,
      );
    }

    final labelStyle = (theme.textTheme.labelLarge ?? const TextStyle())
        .copyWith(fontSize: 14, fontWeight: FontWeight.w600);

    // The Material button handles pointer, keyboard and semantics, and is
    // drawn without a fill of its own. The animated box behind it is the fill.
    return Stack(
      alignment: Alignment.center,
      children: [
        Positioned.fill(
          child: AnimatedContainer(
            duration: _kFade,
            curve: Curves.easeOutCubic,
            decoration: BoxDecoration(
              color: fill,
              border: border,
              borderRadius: radius,
            ),
          ),
        ),
        FilledButton(
          onPressed: busy ? null : widget.onPressed,
          onHover: (hovering) => setState(() => _hovered = hovering),
          onFocusChange: (focused) => setState(() => _focused = focused),
          style: FilledButton.styleFrom(
            backgroundColor: Colors.transparent,
            disabledBackgroundColor: Colors.transparent,
            elevation: 0,
            minimumSize: const Size(0, _kHeight),
            padding: const EdgeInsets.symmetric(horizontal: 14),
            tapTargetSize: MaterialTapTargetSize.shrinkWrap,
            visualDensity: VisualDensity.standard,
            shape: RoundedRectangleBorder(borderRadius: radius),
            textStyle: labelStyle,
          ).copyWith(
            // Only the press leaves a mark, and a busy button takes none. The
            // fill already follows the pointer, and an ink highlight on top of
            // it would double it.
            overlayColor: WidgetStateProperty.resolveWith(
              (states) => !busy && states.contains(WidgetState.pressed)
                  ? Colors.black.withOpacity(0.08)
                  : Colors.transparent,
            ),
          ),
          child: TweenAnimationBuilder<Color?>(
            tween: ColorTween(end: ink),
            duration: _kFade,
            curve: Curves.easeOutCubic,
            builder: (context, color, child) => IconTheme.merge(
              data: IconThemeData(color: color),
              child: DefaultTextStyle(
                style: labelStyle.copyWith(color: color),
                child: child!,
              ),
            ),
            child: Builder(
              builder: (context) {
                final ink = DefaultTextStyle.of(context).style.color;
                final Widget leading;
                if (busy && widget.leading == null) {
                  leading = SizedBox.square(
                    dimension: 14,
                    child: CircularProgressIndicator(
                      strokeWidth: 2,
                      color: ink,
                    ),
                  );
                } else if (widget.leading != null) {
                  leading = AnimatedBuilder(
                    animation: _turn,
                    child: Icon(widget.leading, size: 16),
                    builder: (context, child) => Transform.rotate(
                      angle: _turn.value * 2 * math.pi,
                      child: child,
                    ),
                  );
                } else {
                  leading = const SizedBox.shrink();
                }
                return Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    if (busy || widget.leading != null) ...[
                      leading,
                      const SizedBox(width: 6),
                    ],
                    Text(widget.label),
                    if (widget.trailing != null) ...[
                      const SizedBox(width: 4),
                      // The arrow steps out under the pointer, towards the
                      // device it connects to.
                      AnimatedSlide(
                        offset: hovered ? const Offset(0.125, 0) : Offset.zero,
                        duration: _kFade,
                        curve: Curves.easeOutCubic,
                        child: Icon(widget.trailing, size: 16),
                      ),
                    ],
                  ],
                );
              },
            ),
          ),
        ),
      ],
    );
  }
}
