<?php

$this->title = $title;
$items = $this->context->menu;
?>
<h1><?= $this->brand() ?></h1>
<p><?= $post->title ?></p>
<p><?= $hint ?? '' ?></p>
<?= $this->render('_part', ['post' => $post]) ?>
