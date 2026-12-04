import styles from "./QuestionParts.module.css";

/** The mark on the option the agent would pick. */
export function RecommendedMark() {
  return <span className={styles.recommended}>Recommended</span>;
}

/** "Question 2 of 3", shown only when a question has several parts. */
export function PartCount({ index, total }: { index: number; total: number }) {
  if (total < 2) return null;
  return (
    <span className={styles.count}>
      Question {index + 1} of {total}
    </span>
  );
}
