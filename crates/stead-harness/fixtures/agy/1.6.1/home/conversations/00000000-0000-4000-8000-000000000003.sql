CREATE TABLE `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
CREATE TABLE `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
CREATE INDEX `idx_steps_status` ON `steps`(`status`);
CREATE INDEX `idx_steps_step_type` ON `steps`(`step_type`);
CREATE TABLE `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
CREATE TABLE `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
CREATE TABLE `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
CREATE TABLE `trajectory_metadata_blob` (`id` text DEFAULT "main",`data` blob,PRIMARY KEY (`id`));
CREATE TABLE `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
INSERT INTO trajectory_meta VALUES ('00000000-0000-4000-8000-000000000013', '00000000-0000-4000-8000-000000000003', 4, 17);
-- CortexTrajectoryReference {trajectory_id: "00000000-0000-4000-8000-000000000011", step_index: 9, trajectory_type: 4, step_type: 15, reference_type: FORK, conversation_id: "00000000-0000-4000-8000-000000000001"}
INSERT INTO parent_references VALUES (0, x'0a2430303030303030302d303030302d343030302d383030302d30303030303030303030313110091804200f2802322430303030303030302d303030302d343030302d383030302d303030303030303030303031');
