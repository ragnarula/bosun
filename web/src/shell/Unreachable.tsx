import styles from "./Unreachable.module.css";

/** Says that the newest poll of the control plane failed. */
export function Unreachable() {
  return (
    <p role="status" className={styles.unreachable}>
      Cannot reach the control plane
    </p>
  );
}
